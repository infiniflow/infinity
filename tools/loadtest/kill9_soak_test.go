package loadtest

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/apache/thrift/lib/go/thrift"
	infinity "github.com/infiniflow/infinity-go-sdk"
)

// TestKill9Soak owns the server and runs the normal load phases against it.
// Set LT_KILL9_BIN, LT_MAPPING and LT_MODEL to enable it.
func TestKill9Soak(t *testing.T) {
	bin := os.Getenv("LT_KILL9_BIN")
	if bin == "" {
		t.Skip("set LT_KILL9_BIN to the Rust Infinity binary")
	}
	interval := time.Duration(getenvInt("LT_KILL9_INTERVAL_SECONDS", 15)) * time.Second
	recovery := time.Duration(getenvInt("LT_KILL9_RECOVERY_SECONDS", 120)) * time.Second
	if interval <= 0 || recovery <= 0 {
		t.Fatal("kill interval and recovery timeout must be positive")
	}
	if os.Getenv("LT_CREATE_ONLY") != "" || os.Getenv("LT_KEEP_TABLES") != "" {
		t.Fatal("unset LT_CREATE_ONLY and LT_KEEP_TABLES to exercise the full lifecycle")
	}
	address, err := localAddress()
	if err != nil {
		t.Fatal(err)
	}
	httpAddress, err := localAddress()
	if err != nil {
		t.Fatal(err)
	}
	cfg := loadConfig(t, address)
	root, err := filepath.Abs(filepath.Join("..", "..", ".scratch"))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Fatal(err)
	}
	dir, err := os.MkdirTemp(root, "loadtest-kill9-")
	if err != nil {
		t.Fatal(err)
	}
	t.Logf("kill9 logs and data: %s", dir)
	soak := &kill9Soak{}
	soak.phase.Store("setup")
	stop := make(chan struct{})
	done := make(chan error, 1)
	ready := make(chan struct{})
	go func() {
		done <- soak.supervise(t, bin, dir, address, httpAddress, interval, recovery, ready, stop)
	}()
	supervisorDone := false
	defer func() {
		if supervisorDone {
			return
		}
		close(stop)
		if err := <-done; err != nil {
			t.Errorf("kill9 supervisor: %v", err)
		}
	}()
	select {
	case <-ready:
	case err := <-done:
		supervisorDone = true
		t.Fatalf("start kill9 supervisor: %v", err)
	case <-time.After(recovery + time.Second):
		t.Fatal("initial server startup did not become ready")
	}
	run := &Run{Cfg: cfg, T: t, soak: soak}
	run.Execute()
	if soak.generation.Load() == 0 {
		t.Fatal("no scheduled kill occurred before the workload finished")
	}
}

type kill9Soak struct {
	mu         sync.Mutex // held while replacing the server and probing readiness
	err        error
	generation atomic.Int64
	phase      atomic.Value
	current    atomic.Pointer[kill9Round]
}

type kill9Round struct {
	number  int64
	phase   string
	started time.Time
	mu      sync.Mutex
	first   map[string]kill9RequestTiming
}

type kill9RequestTiming struct {
	issued  time.Time
	replied time.Time
}

func (s *kill9Soak) recordSuccess(generation int64, operation string, issued time.Time) {
	round := s.current.Load()
	if round == nil || round.number != generation {
		return
	}
	phase := s.phase.Load().(string)
	if phase != round.phase && !(round.phase == "setup" && phase == "connect") {
		return
	}
	if phase == "mixed" && operation != "query" && operation != "insert" {
		return
	}
	if phase != "connect" && operation == "get database" {
		return
	}
	replied := time.Now()
	round.mu.Lock()
	defer round.mu.Unlock()
	first := round.first[operation]
	if first.issued.IsZero() || issued.Before(first.issued) {
		first.issued = issued
	}
	if first.replied.IsZero() || replied.Before(first.replied) {
		first.replied = replied
	}
	round.first[operation] = first
}

func (s *kill9Soak) logWorkloadRecovery(t *testing.T) {
	round := s.current.Load()
	if round == nil {
		return
	}
	round.mu.Lock()
	defer round.mu.Unlock()
	operations := make([]string, 0, len(round.first))
	for operation := range round.first {
		operations = append(operations, operation)
	}
	sort.Strings(operations)
	for _, operation := range operations {
		first := round.first[operation]
		t.Logf("kill9 round %d: first confirmed workload request issued after %s, first success returned after %s (phase=%s operation=%s)",
			round.number, first.issued.Sub(round.started).Round(time.Millisecond),
			first.replied.Sub(round.started).Round(time.Millisecond), round.phase, operation)
	}
	if len(operations) == 0 {
		t.Logf("kill9 round %d: no successful workload request observed in phase %s before the round ended", round.number, round.phase)
	}
}

func localAddress() (string, error) {
	socket, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		return "", err
	}
	defer socket.Close()
	return socket.Addr().String(), nil
}

func (s *kill9Soak) supervise(t *testing.T, bin, dir, address, httpAddress string, interval, recovery time.Duration, ready chan<- struct{}, stop <-chan struct{}) (result error) {
	defer s.logWorkloadRecovery(t)
	defer func() {
		if result != nil {
			s.mu.Lock()
			s.err = result
			s.mu.Unlock()
		}
	}()
	host, port, err := splitHostPort(address)
	if err != nil {
		return err
	}
	round := 0
	s.mu.Lock()
	cmd, exited, err := startKill9Server(bin, dir, address, httpAddress, round)
	if err == nil {
		err = waitKill9Ready(host, port, recovery, exited)
	}
	if err != nil {
		s.err = err
		s.mu.Unlock()
		stopKill9Server(cmd, exited)
		return err
	}
	close(ready)
	s.mu.Unlock()

	for {
		timer := time.NewTimer(interval)
		select {
		case <-stop:
			timer.Stop()
			stopKill9Server(cmd, exited)
			return nil
		case <-exited:
			timer.Stop()
			return fmt.Errorf("server exited unexpectedly during %s: %v", s.phase.Load(), cmd.ProcessState)
		case <-timer.C:
		}
		s.logWorkloadRecovery(t)
		s.mu.Lock()
		round++
		phase := s.phase.Load().(string)
		t.Logf("kill9 round %d: pid=%d phase=%s", round, cmd.Process.Pid, phase)
		started := time.Now()
		s.current.Store(&kill9Round{number: int64(round), phase: phase, started: started, first: make(map[string]kill9RequestTiming)})
		s.generation.Add(1)
		if err := cmd.Process.Kill(); err != nil {
			s.err = err
			s.mu.Unlock()
			<-exited
			return fmt.Errorf("send SIGKILL: %w", err)
		}
		<-exited
		if status := cmd.ProcessState.Sys().(syscall.WaitStatus); status.Signal() != syscall.SIGKILL {
			err := fmt.Errorf("server exited before SIGKILL: %v", cmd.ProcessState)
			s.err = err
			s.mu.Unlock()
			return err
		}
		cmd, exited, err = startKill9Server(bin, dir, address, httpAddress, round)
		if err == nil {
			err = waitKill9Ready(host, port, recovery, exited)
		}
		if err != nil {
			s.err = err
			s.mu.Unlock()
			stopKill9Server(cmd, exited)
			return fmt.Errorf("round %d recovery: %w", round, err)
		}
		t.Logf("kill9 round %d: Thrift ready after %s", round, time.Since(started).Round(time.Millisecond))
		s.mu.Unlock()
	}
}

func startKill9Server(bin, dir, address, httpAddress string, round int) (*exec.Cmd, <-chan struct{}, error) {
	log, err := os.Create(filepath.Join(dir, fmt.Sprintf("server-%03d.log", round)))
	if err != nil {
		return nil, nil, err
	}
	defer log.Close()
	cmd := exec.Command(bin, "serve", filepath.Join(dir, "db"), address)
	cmd.Env = append(os.Environ(), "INFINITY_HTTP_BIND="+httpAddress)
	cmd.Stdout, cmd.Stderr = log, log
	if err := cmd.Start(); err != nil {
		return nil, nil, err
	}
	exited := make(chan struct{})
	go func() {
		_ = cmd.Wait()
		close(exited)
	}()
	return cmd, exited, nil
}

func stopKill9Server(cmd *exec.Cmd, exited <-chan struct{}) {
	if cmd != nil {
		_ = cmd.Process.Kill()
		<-exited
	}
}

func waitKill9Ready(host string, port int, timeout time.Duration, exited <-chan struct{}) error {
	deadline := time.NewTimer(timeout)
	defer deadline.Stop()
	tick := time.NewTicker(200 * time.Millisecond)
	defer tick.Stop()
	for {
		select {
		case <-exited:
			return errors.New("server exited during startup")
		case <-deadline.C:
			return fmt.Errorf("Thrift readiness timed out after %s", timeout)
		case <-tick.C:
			conn, err := infinity.NewInfinityConnectionWithConfig(infinity.NetworkAddress{IP: host, Port: port},
				&thrift.TConfiguration{ConnectTimeout: time.Second, SocketTimeout: time.Second})
			if err == nil {
				_, err = conn.ListDatabases()
				_, _ = conn.Disconnect()
				if err == nil {
					return nil
				}
			}
		}
	}
}

func (r *Run) connectClient(host string, port int) (*Engine, error) {
	if r.soak == nil || !r.databaseOpened {
		return Connect(host, port, r.dbName, r.mapping, 1024)
	}
	// A recovery connection must open the original database.
	conn, err := infinity.Connect(infinity.NetworkAddress{IP: host, Port: port})
	if err != nil {
		return nil, err
	}
	db, err := conn.GetDatabase(r.dbName)
	if err != nil {
		_, _ = conn.Disconnect()
		return nil, fmt.Errorf("get database %q: %w", r.dbName, err)
	}
	return &Engine{Conn: conn, DB: db, DBName: r.dbName, Mapping: r.mapping, Dim: 1024}, nil
}

type loadClient struct {
	*Engine
	onSuccess func(string, time.Time)
}

func (e *loadClient) requestStarted() time.Time {
	if e.onSuccess != nil {
		return time.Now()
	}
	return time.Time{}
}

func (e *loadClient) succeeded(operation string, started time.Time) {
	if e.onSuccess != nil {
		e.onSuccess(operation, started)
	}
}

// CreateTable issues CREATE TABLE with the mapping's columns plus the vector
// column, then the indexes.
//
// Indexes are created before any row is inserted, which is production's order
// (RAGFlow creates them in createChunkStoreWithDB) and costs ~4.7x in ingest
// throughput versus loading first. That is the number that predicts the
// migration, so it is the default here; the builder-order variant is a flag.
func (e *loadClient) CreateTable(name string, withIndexes bool, sparsegram bool) (*infinity.Table, error) {
	if e.onSuccess == nil {
		return e.Engine.CreateTable(name, withIndexes, sparsegram)
	}
	cols, err := e.Mapping.ColumnTypes(e.Dim)
	if err != nil {
		return nil, err
	}
	schema := make(infinity.TableSchema, 0, len(cols))
	for _, c := range cols {
		schema = append(schema, &infinity.ColumnDefinition{Name: c[0], DataType: c[1]})
	}
	started := e.requestStarted()
	table, err := e.DB.CreateTable(name, schema, infinity.ConflictTypeIgnore)
	if err != nil {
		return nil, fmt.Errorf("create table %s: %w", name, err)
	}
	e.succeeded("create table", started)
	if !withIndexes {
		return table, nil
	}
	if err := e.CreateIndexes(table, sparsegram); err != nil {
		return nil, err
	}
	return table, nil
}

// CreateIndexes adds the full-text, secondary and HNSW indexes for a table.
//
// It is separate from CreateTable so the P1b variant (load, then index) can call
// it after the import.
func (e *loadClient) CreateIndexes(table *infinity.Table, sparsegram bool) error {
	if e.onSuccess == nil {
		return e.Engine.CreateIndexes(table, sparsegram)
	}
	for _, ft := range e.Mapping.FullTextIndexes(sparsegram) {
		col, an := ft[0], ft[1]
		name := SafeIndexName("ft_", col, an)
		started := e.requestStarted()
		if _, err := table.CreateIndex(name,
			infinity.NewIndexInfo(col, infinity.IndexTypeFullText, map[string]string{"ANALYZER": an}),
			infinity.ConflictTypeIgnore, ""); err != nil {
			return fmt.Errorf("create fulltext index %s: %w", name, err)
		}
		e.succeeded("create index", started)
	}
	for _, col := range e.Mapping.SecondaryIndexes() {
		name := SafeIndexName("sec_", col, "")
		name = strings.TrimSuffix(name, "_")
		started := e.requestStarted()
		if _, err := table.CreateIndex(name,
			infinity.NewIndexInfo(col, infinity.IndexTypeSecondary, nil),
			infinity.ConflictTypeIgnore, ""); err != nil {
			return fmt.Errorf("create secondary index %s: %w", name, err)
		}
		e.succeeded("create index", started)
	}
	vecCol := VectorColumn(e.Dim)
	started := e.requestStarted()
	if _, err := table.CreateIndex("vec_idx",
		infinity.NewIndexInfo(vecCol, infinity.IndexTypeHnsw, map[string]string{
			"M": "16",
			// 100 is Elasticsearch's default `ef_construction`, and RAGFlow's ES
			// mappings set no `index_options` at all - so 100 is the value the
			// production path actually runs with. The earlier 50 made every
			// insert compare half as many candidates and was not the workload
			// being compared against.
			"ef_construction": "100",
			"metric":          "cosine",
			// No `encode`: the default is `Plain`, which stores the f32 vectors
			// as inserted and computes an f32 dot product. `lvq` compresses to
			// i8 (4x less memory, 4x fewer instructions) but it is a lossy
			// approximation that ES does not use, so leaving it on compared
			// Infinity's quantized path against ES's exact one.
		}),
		infinity.ConflictTypeIgnore, ""); err != nil {
		return fmt.Errorf("create hnsw index: %w", err)
	}
	e.succeeded("create index", started)
	return nil
}

func (e *loadClient) IngestBatch(table *infinity.Table, rows []Row, vectors []float32) error {
	started := e.requestStarted()
	err := e.Engine.IngestBatch(table, rows, vectors)
	if err == nil && len(rows) > 0 {
		e.succeeded("insert", started)
	}
	return err
}

func (e *loadClient) RunQuery(ctx context.Context, spec QuerySpec) (int, error) {
	started := e.requestStarted()
	rows, err := e.Engine.RunQuery(ctx, spec)
	if err == nil {
		e.succeeded("query", started)
	}
	return rows, err
}

func (r *Run) runQueries(ctx context.Context, specs []QuerySpec) []Timed {
	if r.soak == nil {
		clients := make([]*Engine, len(r.clients))
		for i, client := range r.clients {
			clients[i] = client.Engine
		}
		if len(clients) == 1 {
			return clients[0].RunSequential(ctx, specs)
		}
		return RunConcurrent(ctx, clients, specs)
	}

	results := make([]Timed, len(specs))
	jobs := make(chan int, len(specs))
	for i := range specs {
		jobs <- i
	}
	close(jobs)
	var workers sync.WaitGroup
	for _, client := range r.clients[:min(len(r.clients), len(specs))] {
		workers.Add(1)
		go func() {
			defer workers.Done()
			for i := range jobs {
				started := time.Now()
				rows, err := client.RunQuery(ctx, specs[i])
				results[i] = Timed{Kind: specs[i].Kind, Rows: rows, Err: err, Latency: time.Since(started)}
			}
		}()
	}
	workers.Wait()
	return results
}

func (r *Run) openClients(host string, port int) error {
	for len(r.clients) < r.Cfg.Connections {
		started := time.Now()
		engine, err := r.connectClient(host, port)
		if err != nil {
			return fmt.Errorf("connect client %d/%d: %w", len(r.clients)+1, r.Cfg.Connections, err)
		}
		eng := &loadClient{Engine: engine}
		if r.soak != nil {
			generation := r.clientGeneration
			eng.onSuccess = func(operation string, started time.Time) { r.soak.recordSuccess(generation, operation, started) }
			eng.succeeded("get database", started)
		}
		r.databaseOpened = true
		r.clients = append(r.clients, eng)
	}
	if len(r.clients) == 0 {
		return errors.New("no Thrift clients")
	}
	r.engine = r.clients[0]
	return nil
}

func (r *Run) closeClients() {
	for _, client := range r.clients {
		client.Close()
	}
	r.clients = nil
	r.engine = nil
}

func (r *Run) failPhase(err error) {
	if r.soak == nil {
		r.T.Fatal(err)
	}
	r.phaseErr = err
}

func (r *Run) interrupted(err error) bool {
	if err == nil || r.soak == nil || r.clientGeneration == r.soak.generation.Load() {
		return false
	}
	var sdkErr *infinity.InfinityException
	if errors.As(err, &sdkErr) {
		return sdkErr.ErrorCode == int(infinity.ErrorCodeCantConnectServer) || sdkErr.ErrorCode == int(infinity.ErrorCodeClientClose)
	}
	// Teardown collects printable errors from multiple workers.
	return strings.Contains(err.Error(), "InfinityException("+strconv.Itoa(int(infinity.ErrorCodeCantConnectServer))+",") ||
		strings.Contains(err.Error(), "InfinityException("+strconv.Itoa(int(infinity.ErrorCodeClientClose))+",")
}

func (r *Run) runPhase(name string, run func()) {
	r.phaseTable = 0
	r.phaseDumpIndexOffset = 0
	if r.soak == nil {
		run()
		return
	}
	r.soak.phase.Store(name)
	host, port, err := splitHostPort(r.Cfg.Server)
	if err != nil {
		r.T.Fatal(err)
	}
	for {
		r.soak.mu.Lock()
		generation, err := r.soak.generation.Load(), r.soak.err
		r.soak.mu.Unlock()
		if err != nil {
			r.T.Fatal(err)
		}
		r.phaseErr = nil
		if generation != r.clientGeneration {
			r.closeClients()
		}
		r.clientGeneration = generation
		if r.engine == nil {
			started := time.Now()
			r.phaseErr = r.openClients(host, port)
			var sdkErr *infinity.InfinityException
			if r.droppingDatabase && errors.As(r.phaseErr, &sdkErr) && sdkErr.ErrorCode == int(infinity.ErrorCodeDBNotExist) {
				// The previous DROP committed before its connection was killed.
				r.soak.recordSuccess(generation, "verify database dropped", started)
				return
			}
		}
		if r.phaseErr == nil {
			run()
		}
		if r.phaseErr == nil {
			return
		}
		if !r.interrupted(r.phaseErr) {
			r.T.Fatalf("%s: %v", name, r.phaseErr)
		}
		r.T.Logf("%s interrupted by scheduled SIGKILL; continuing after recovery", name)
		r.closeClients()
	}
}
