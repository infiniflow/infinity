package loadtest

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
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
	stopSupervisor := func() {
		soak.killMu.Lock()
		close(stop)
		soak.killMu.Unlock()
	}
	supervisorDone := false
	defer func() {
		if supervisorDone {
			return
		}
		stopSupervisor()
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
	stopSupervisor()
	err = <-done
	supervisorDone = true
	if err != nil {
		t.Fatalf("kill9 supervisor: %v", err)
	}
	if soak.generation.Load() == 0 {
		t.Fatal("no scheduled kill occurred before the workload finished")
	}
	if getenvInt("LT_KILL9_AT_ROWS_2", 0) > 0 && soak.generation.Load() < 2 {
		t.Error("workload finished before the requested second row-triggered kill")
	}
	// A run that hit a cap is **not** a completed acceptance: the workload was
	// left to finish after the killing stopped, so the phases a kill was meant
	// to land in were not all covered. Say so rather than letting the pass
	// stand for coverage it does not have.
	if cap, _ := soak.capHit.Load().(string); cap != "" {
		t.Errorf("KILL9 RUN INCOMPLETE: stopped by %s after %d generation(s); the phases after that point were not covered by a kill — this run is a coverage report, not a passing acceptance",
			cap, soak.generation.Load())
	}
}

type kill9Soak struct {
	killMu     sync.Mutex // orders workload shutdown against sending SIGKILL
	mu         sync.Mutex // held while replacing the server and probing readiness
	err        error
	generation atomic.Int64
	phase      atomic.Value
	current    atomic.Pointer[kill9Round]
	// Successful workload operations, per phase, across the whole run: the
	// number a round reports as "how much work this generation actually did".
	// A phase that restarts from scratch after a kill re-runs what it already
	// finished, so the per-round delta can stay flat while the phase never
	// completes - which is what the no-progress diagnostic below looks for.
	opsMu      sync.Mutex
	opsByPhase map[string]int64
	// `query` successes only, so a round can report queries completed without
	// the INSERT batches of an ingest phase mixed in.
	queriesByPhase map[string]int64
	// Query-phase progress: the completed-set size, published by the workload.
	// A set size, not an accumulation of successes - that is what tells a
	// resuming phase from one that re-runs the same queries.
	uniqueMu      sync.Mutex
	uniqueByPhase map[string]int64
	// Which cap stopped the killing, empty when the workload finished on its
	// own. Reported by the test so an unfinished run cannot read as a pass.
	capHit atomic.Value
	// Rows the server has acknowledged (an INSERT batch whose reply arrived),
	// and the batches still in flight. A row-triggered kill waits for
	// `confirmed` to pass its target, so two arms with different ingest
	// throughput die at the same write progress instead of at the same clock.
	confirmed atomic.Int64
	inflight  atomic.Int64
	// The first acknowledged batch, so the trigger can report the ingest window
	// alone: since_ready also carries the setup that runs after the server is up.
	firstBatchNs atomic.Int64
	rowsMu       sync.Mutex
	perTable     map[int]int
}

// noteBatch records one acknowledged INSERT batch of `n` rows on table `idx`.
func (s *kill9Soak) noteBatch(idx, n int) {
	if s.firstBatchNs.Load() == 0 {
		s.firstBatchNs.CompareAndSwap(0, time.Now().UnixNano())
	}
	s.confirmed.Add(int64(n))
	s.rowsMu.Lock()
	if s.perTable == nil {
		s.perTable = make(map[int]int)
	}
	s.perTable[idx] += n
	s.rowsMu.Unlock()
}

// noteInflight moves the count of INSERT batches that have been sent but whose
// reply has not arrived, which is what a row-triggered kill cannot wait for.
func (s *kill9Soak) noteInflight(delta int64) { s.inflight.Add(delta) }

// A published full-text chunk, as `INF_FT_PUBLISH_LOG=1` makes the engine log it
// right after the record reaches the catalog:
//
//	[FT] published <db>.<table>.<index> chunk_id=3 base_row_id=512 rows=512
//
// flushCatalog runs `FLUSH CATALOG` (the catalog store's flush, not a
// checkpoint) and returns how long it took. Used by the persistence experiment:
// the same chunk that is invisible after a plain kill must be mountable once a
// flush has made its record durable.
func flushCatalog(httpAddr string, stop <-chan struct{}) (time.Duration, error) {
	body := strings.NewReader(`{"sql":"FLUSH CATALOG"}`)
	start := time.Now()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	go func() {
		select {
		case <-stop:
			cancel()
		case <-ctx.Done():
		}
	}()
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, "http://"+httpAddr+"/query", body)
	if err != nil {
		return time.Since(start), err
	}
	req.Header.Set("Content-Type", "application/json")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return time.Since(start), err
	}
	defer resp.Body.Close()
	payload, err := io.ReadAll(resp.Body)
	if err != nil {
		return time.Since(start), err
	}
	if resp.StatusCode != http.StatusOK {
		return time.Since(start), fmt.Errorf("status %d: %s", resp.StatusCode, string(payload))
	}
	if strings.Contains(string(payload), "\"error\"") {
		return time.Since(start), fmt.Errorf("%s", string(payload))
	}
	return time.Since(start), nil
}

var publishedRE = regexp.MustCompile(`\[FT\] published source=(\S+) table=([\w.]+) index=([A-Za-z0-9_]+) base=(\S+) rows=(\d+) chunk_id=(\d+)`)

// publishWatch tails one server log and reports the first table that has
// published **every** wanted index, so a kill can fire on an observed record
// rather than on a clock or a row count.
type publishWatch struct {
	path string
	off  int64
	want []string
	seen map[string]map[string]string
}

func newPublishWatch(path string, want []string) *publishWatch {
	return &publishWatch{path: path, want: want, seen: map[string]map[string]string{}}
}

// poll returns the table and a per-index summary once every wanted index of one
// table has a published chunk, or ("", "") when not yet.
func (w *publishWatch) poll() (string, string) {
	f, err := os.Open(w.path)
	if err != nil {
		return "", ""
	}
	defer f.Close()
	if _, err := f.Seek(w.off, io.SeekStart); err != nil {
		return "", ""
	}
	data, err := io.ReadAll(f)
	if err != nil {
		return "", ""
	}
	// Only complete lines: a partial record is left for the next poll.
	end := bytes.LastIndexByte(data, '\n')
	if end < 0 {
		return "", ""
	}
	data = data[:end+1]
	w.off += int64(len(data))
	// Field parsing, not a regex: the line is JSON-wrapped and the regex escaping
	// is one more thing to get wrong (it was: a doubled backslash made every
	// publish invisible to the watch).
	for _, line := range strings.Split(string(data), "\n") {
		at := strings.Index(line, "[FT] published source=")
		if at < 0 {
			continue
		}
		table, index, chunk, base, rows := "", "", "", "", ""
		for _, field := range strings.Fields(line[at:]) {
			value := strings.TrimRight(field, "\"},")
			switch {
			case strings.HasPrefix(value, "table="):
				table = strings.TrimPrefix(value, "table=")
			case strings.HasPrefix(value, "index="):
				index = strings.TrimPrefix(value, "index=")
			case strings.HasPrefix(value, "chunk_id="):
				chunk = strings.TrimPrefix(value, "chunk_id=")
			case strings.HasPrefix(value, "base="):
				base = strings.TrimPrefix(value, "base=")
			case strings.HasPrefix(value, "rows="):
				rows = strings.TrimPrefix(value, "rows=")
			}
		}
		if table == "" || index == "" {
			continue
		}
		for _, want := range w.want {
			if index != want {
				continue
			}
			if w.seen[table] == nil {
				w.seen[table] = map[string]string{}
			}
			w.seen[table][index] = fmt.Sprintf("chunk_id=%s base=%s rows=%s", chunk, base, rows)
		}
	}
	for table, got := range w.seen {
		detail := ""
		complete := true
		for _, want := range w.want {
			v, ok := got[want]
			if !ok {
				complete = false
				break
			}
			detail += want + "[" + v + "] "
		}
		if complete {
			return table, detail
		}
	}
	return "", ""
}

// perTableRows is every table's confirmed row count, ascending: the row target
// is a total, and which tables have crossed the seal threshold is a separate
// question (a table still below it has no chunk to recover).
func (s *kill9Soak) perTableRows() []int {
	s.rowsMu.Lock()
	defer s.rowsMu.Unlock()
	out := make([]int, 0, len(s.perTable))
	for _, n := range s.perTable {
		out = append(out, n)
	}
	sort.Ints(out)
	return out
}

// rowProgress is the confirmed total plus how many tables have crossed `rows`.
func (s *kill9Soak) rowProgress(rows int) (int64, int64, int, int, int) {
	s.rowsMu.Lock()
	defer s.rowsMu.Unlock()
	over, min, max := 0, 0, 0
	first := true
	for _, n := range s.perTable {
		if n >= rows {
			over++
		}
		if first || n < min {
			min = n
		}
		if first || n > max {
			max = n
		}
		first = false
	}
	return s.confirmed.Load(), s.inflight.Load(), over, min, max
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

// noteOp counts one successful workload operation against the phase it ran in.
//
// Counted for every generation, not only the one a round is watching: the
// question "did this phase make progress" is about the workload, and a phase
// that restarts after a kill has to be seen re-doing its work.
func (s *kill9Soak) noteOp(phase, operation string) {
	s.opsMu.Lock()
	defer s.opsMu.Unlock()
	if s.opsByPhase == nil {
		s.opsByPhase = map[string]int64{}
		s.queriesByPhase = map[string]int64{}
	}
	s.opsByPhase[phase]++
	if operation == "query" {
		s.queriesByPhase[phase]++
	}
}

// progress is the operations and queries the phase has completed so far.
func (s *kill9Soak) progress(phase string) (int64, int64) {
	s.opsMu.Lock()
	defer s.opsMu.Unlock()
	return s.opsByPhase[phase], s.queriesByPhase[phase]
}

// queryUnique is the size of the running query phase's completed set.
//
// The workload publishes it rather than the soak counting its own successes:
// only the phase knows which spec indexes are done, and that set - not a total
// of successes - is what a resuming phase advances.
func (s *kill9Soak) queryUnique(phase string) int64 {
	s.uniqueMu.Lock()
	defer s.uniqueMu.Unlock()
	return s.uniqueByPhase[phase]
}

// setQueryUnique publishes the completed-set size for a query phase.
func (s *kill9Soak) setQueryUnique(phase string, n int) {
	s.uniqueMu.Lock()
	defer s.uniqueMu.Unlock()
	if s.uniqueByPhase == nil {
		s.uniqueByPhase = map[string]int64{}
	}
	s.uniqueByPhase[phase] = int64(n)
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
	s.noteOp(phase, operation)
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
	// How many queries this phase has completed in total, so a reader can tell
	// a phase that is advancing from one that restarts and re-runs the same
	// queries after every kill.
	ops, queries := s.progress(round.phase)
	t.Logf("kill9 round %d: phase %s has completed %d operation(s), %d query(ies) in total", round.number, round.phase, ops, queries)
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
	// The kill loop has no natural end other than the workload finishing, and a
	// phase that restarts from scratch after every kill can keep it from ever
	// finishing. These two caps make a non-converging run report itself instead
	// of spinning: `LT_KILL9_MAX_ROUNDS` bounds the rounds, and a run of rounds
	// with no completed operation stops it early.
	maxRounds := getenvInt("LT_KILL9_MAX_ROUNDS", 0)
	maxStalled := getenvInt("LT_KILL9_MAX_STALLED_ROUNDS", 3)
	var prevOps, prevUnique int64
	var prevUniquePhase string
	stalled := 0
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
	readyAt := time.Now()

	// Round 1's kill is a condition on **observed state**, not on a clock:
	//   - `LT_KILL9_WATCH=<index>,…` fires when one table has published a chunk
	//     for every named index (the engine logs it right after the record
	//     reaches the catalog), so "seal never finished" and "the record was
	//     lost" are distinguishable;
	//   - `LT_KILL9_AT_ROWS` is the observation cap: reaching it without a
	//     publish is recorded as "no publish observed at this progress" and
	//     fails the targeted run.
	// With no watch it degrades to the row trigger the earlier comparison used.
	targetRows := int64(getenvInt("LT_KILL9_AT_ROWS", 0))
	// The same condition for the **second** kill, so the loop's round 2 (the
	// slowest one) can be pinned instead of left to the clock.
	targetRows2 := int64(getenvInt("LT_KILL9_AT_ROWS_2", 0))
	var watchNames []string
	for _, n := range strings.Split(os.Getenv("LT_KILL9_WATCH"), ",") {
		if n = strings.TrimSpace(n); n != "" {
			watchNames = append(watchNames, n)
		}
	}
	for {
		// A cap means the killing is over. Check it before any trigger is
		// chosen: a row target for round 2 would otherwise wait for its rows
		// and fire a second SIGKILL after `LT_KILL9_MAX_ROUNDS=1` had already
		// capped the run. The server keeps running so the workload can finish,
		// and an exit during that wait is still reported as an error.
		if cap, _ := s.capHit.Load().(string); cap != "" {
			select {
			case <-stop:
				stopKill9Server(cmd, exited)
				return nil
			case <-exited:
				return fmt.Errorf("server exited after %s: %v", cap, cmd.ProcessState)
			}
		}

		if (targetRows > 0 || len(watchNames) > 0) && round == 0 {
			var watcher *publishWatch
			if len(watchNames) > 0 {
				watcher = newPublishWatch(filepath.Join(dir, "server-000.log"), watchNames)
			}
			deadline := time.Now().Add(5 * time.Minute)
			tick := time.NewTicker(5 * time.Millisecond)
			observed := ""
			for {
				if watcher != nil {
					if table, detail := watcher.poll(); table != "" {
						observed = table
						t.Logf("kill9 round 1: publish observed table=%s %s", table, detail)
						break
					}
				}
				if targetRows > 0 && s.confirmed.Load() >= targetRows {
					if watcher != nil {
						tick.Stop()
						stopKill9Server(cmd, exited)
						return fmt.Errorf("round 1: watch target %v never published by the %d-row cap", watchNames, targetRows)
					}
					break
				}
				if time.Now().After(deadline) {
					tick.Stop()
					stopKill9Server(cmd, exited)
					return fmt.Errorf("round 1: requested trigger not reached within 5m (%d rows confirmed, row target %d, watch %v)", s.confirmed.Load(), targetRows, watchNames)
				}
				select {
				case <-stop:
					tick.Stop()
					stopKill9Server(cmd, exited)
					return nil
				case <-exited:
					tick.Stop()
					return fmt.Errorf("server exited unexpectedly during %s: %v", s.phase.Load(), cmd.ProcessState)
				case <-tick.C:
				}
			}
			tick.Stop()
			confirmed, inflight, over, minRows, maxRows := s.rowProgress(512)
			if observed != "" && os.Getenv("LT_KILL9_FLUSH") != "" {
				taken, err := flushCatalog(httpAddress, stop)
				select {
				case <-stop:
					stopKill9Server(cmd, exited)
					return fmt.Errorf("workload stopped before the requested publish-triggered kill")
				default:
				}
				if err != nil {
					t.Errorf("kill9 round 1: FLUSH CATALOG failed after %s: %v", taken.Round(time.Millisecond), err)
				} else {
					t.Logf("kill9 round 1: FLUSH CATALOG took %s", taken.Round(time.Millisecond))
				}
			}
			ingestWindow := time.Duration(0)
			if first := s.firstBatchNs.Load(); first > 0 {
				ingestWindow = time.Since(time.Unix(0, first))
			}
			t.Logf("kill9 round 1: trigger (published=%q) at confirmed_rows=%d inflight_batches=%d tables_ge_512=%d per_table_min=%d per_table_max=%d since_ready=%s ingest_window=%s",
				observed, confirmed, inflight, over, minRows, maxRows,
				time.Since(readyAt).Round(time.Millisecond), ingestWindow.Round(time.Millisecond))
			t.Logf("kill9 round 1: confirmed rows per table (ascending): %v", s.perTableRows())
		} else if targetRows2 > 0 && round == 1 {
			deadline := time.Now().Add(5 * time.Minute)
			tick := time.NewTicker(5 * time.Millisecond)
			for s.confirmed.Load() < targetRows2 {
				if time.Now().After(deadline) {
					tick.Stop()
					stopKill9Server(cmd, exited)
					return fmt.Errorf("round 2: row target %d not reached within 5m (%d confirmed)", targetRows2, s.confirmed.Load())
				}
				select {
				case <-stop:
					tick.Stop()
					stopKill9Server(cmd, exited)
					return nil
				case <-exited:
					tick.Stop()
					return fmt.Errorf("server exited unexpectedly during %s: %v", s.phase.Load(), cmd.ProcessState)
				case <-tick.C:
				}
			}
			tick.Stop()
			confirmed, inflight, over, minRows, maxRows := s.rowProgress(512)
			t.Logf("kill9 round 2: row trigger at confirmed_rows=%d inflight_batches=%d tables_ge_512=%d per_table_min=%d per_table_max=%d",
				confirmed, inflight, over, minRows, maxRows)
		} else {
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
			timer.Stop()
		}
		s.logWorkloadRecovery(t)
		s.mu.Lock()
		round++
		phase := s.phase.Load().(string)
		t.Logf("kill9 round %d: pid=%d phase=%s", round, cmd.Process.Pid, phase)
		confirmed, inflight, over, minRows, maxRows := s.rowProgress(512)
		t.Logf("kill9 round %d: at kill confirmed_rows=%d inflight_batches=%d tables_ge_512=%d per_table_min=%d per_table_max=%d",
			round, confirmed, inflight, over, minRows, maxRows)
		// How much work this generation actually finished, and whether that is
		// more than the last one did. `queries_unique` is the phase's completed
		// **set** size, which is what tells a resuming phase from one that
		// re-runs the same queries: an accumulation of successes would keep
		// rising while the same specs were repeated.
		ops, queries := s.progress(phase)
		unique := s.queryUnique(phase)
		deltaOps, deltaUnique := ops-prevOps, unique-prevUnique
		t.Logf("kill9 round %d: progress phase=%s ops_total=%d queries_total=%d queries_unique=%d ops_this_round=%d unique_this_round=%d",
			round, phase, ops, queries, unique, deltaOps, deltaUnique)
		// Only consecutive rounds **in the same phase** count as a stall: a new
		// phase legitimately starts at zero, so comparing its first round against
		// the previous phase's total would read as no progress and stop the loop
		// before the phase ran at all.
		if phase != prevUniquePhase {
			stalled = 0
		} else if deltaOps == 0 && deltaUnique == 0 {
			stalled++
			t.Logf("kill9 round %d: NO PROGRESS - phase %s completed no operation since the previous round (stalled %d in a row)",
				round, phase, stalled)
		} else {
			stalled = 0
		}
		prevOps, prevUnique, prevUniquePhase = ops, unique, phase
		s.killMu.Lock()
		select {
		case <-stop:
			s.killMu.Unlock()
			s.mu.Unlock()
			stopKill9Server(cmd, exited)
			return nil
		default:
		}
		started := time.Now()
		s.current.Store(&kill9Round{number: int64(round), phase: phase, started: started, first: make(map[string]kill9RequestTiming)})
		s.generation.Add(1)
		err = cmd.Process.Kill()
		s.killMu.Unlock()
		if err != nil {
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
		// The files the killed process left behind, before the restart adds its
		// own. Without this a chunk mounted after the restart could be one the
		// recovery sealed, not one the dead process published. The walk is
		// per restart and unconditional cost, so it is forensics-only.
		if os.Getenv("LT_KILL9_FT_SNAPSHOT") != "" {
			snapshotFTFiles(t, dir, round)
		}
		snapshot := snapshotKill9(t, dir, round)
		recoverStart := time.Now()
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
		t.Logf("kill9 round %d: Thrift ready after %s (snapshot copy %s; %s after SIGKILL)",
			round,
			time.Since(recoverStart).Round(time.Millisecond),
			snapshot.Round(time.Millisecond),
			time.Since(started).Round(time.Millisecond))
		s.mu.Unlock()
		// The condition-triggered comparison needs exactly one kill. Further
		// rounds would only charge the workload's later phases to it.
		if (targetRows > 0 || len(watchNames) > 0) && targetRows2 == 0 {
			interval = 24 * time.Hour
		}
		if targetRows2 > 0 && round >= 2 {
			interval = 24 * time.Hour
		}
		// The two caps. Reaching either one stops the killing and leaves the
		// workload to finish whatever phase it is in, so the run reports itself
		// instead of spinning: a phase that restarts from scratch after every
		// kill would otherwise never complete.
		switch {
		case maxRounds > 0 && round >= maxRounds:
			s.capHit.Store("LT_KILL9_MAX_ROUNDS")
			t.Logf("kill9 round %d: ROUND CAP reached (%d) - stopping further kills; the workload finishes from here", round, maxRounds)
		case maxStalled > 0 && stalled >= maxStalled:
			s.capHit.Store("LT_KILL9_MAX_STALLED_ROUNDS")
			t.Logf("kill9 round %d: STALL CAP reached (%d rounds with no completed operation in phase %s) - stopping further kills", round, stalled, phase)
		}
	}
}

// snapshotFTFiles records every full-text chunk file on disk between the kill
// and the restart, so a chunk mounted by the restart can be told apart from one
// the killed process left behind (and from one it never recorded).
func snapshotFTFiles(t *testing.T, dir string, round int) {
	t.Helper()
	root := filepath.Join(dir, "db", "data")
	out := filepath.Join(dir, fmt.Sprintf("ft-files-before-%03d.txt", round))
	f, err := os.Create(out)
	if err != nil {
		t.Logf("kill9 round %d: ft snapshot: %v", round, err)
		return
	}
	defer f.Close()
	n := 0
	_ = filepath.Walk(root, func(path string, info os.FileInfo, err error) error {
		if err != nil || info == nil || info.IsDir() {
			return nil
		}
		if !strings.HasPrefix(info.Name(), "ft_") {
			return nil
		}
		rel := strings.TrimPrefix(path, dir+string(os.PathSeparator))
		fmt.Fprintf(f, "%s\t%d\n", rel, info.Size())
		n++
		return nil
	})
	t.Logf("kill9 round %d: ft snapshot files=%d -> %s", round, n, filepath.Base(out))
}

// snapshotKill9 copies the data directory after the kill and before the
// restart, so a candidate recovery state can be frozen and replayed later.
// The copy time is reported separately; it is not part of the restart.
func snapshotKill9(t *testing.T, dir string, round int) time.Duration {
	root := os.Getenv("LT_KILL9_SNAPSHOT_DIR")
	if root == "" {
		return 0
	}
	if err := os.MkdirAll(root, 0755); err != nil {
		t.Logf("kill9 round %d: snapshot mkdir: %v", round, err)
		return 0
	}
	dst := filepath.Join(root, fmt.Sprintf("round-%03d", round))
	started := time.Now()
	out, err := exec.Command("cp", "-a", filepath.Join(dir, "db"), dst).CombinedOutput()
	if err != nil {
		t.Logf("kill9 round %d: snapshot copy failed: %v %s", round, err, out)
	}
	return time.Since(started)
}

func startKill9Server(bin, dir, address, httpAddress string, round int) (*exec.Cmd, <-chan struct{}, error) {
	log, err := os.Create(filepath.Join(dir, fmt.Sprintf("server-%03d.log", round)))
	if err != nil {
		return nil, nil, err
	}
	defer log.Close()
	args := []string{"serve", filepath.Join(dir, "db"), address}
	// The dump-threshold comparison changes one server setting and nothing
	// else, so the config path is passed through instead of baked in.
	if cfg := os.Getenv("LT_KILL9_CONFIG"); cfg != "" {
		args = append(args, "-f", cfg)
	}
	cmd := exec.Command(bin, args...)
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

// TestPublishedREMatches pins the publish line the watch parser fires on to
// the exact format the record path writes: a field drift here silently
// disables the watch trigger and the run degrades to the row cap.
func TestPublishedREMatches(t *testing.T) {
	line := `[FT] published source=record table=lt_load_20261124.ragflow_lt_00000 ` +
		`index=ft_content_rag_coarse base=ft_0000000000000380 rows=256 chunk_id=42 id=47`
	m := publishedRE.FindStringSubmatch(line)
	if m == nil {
		t.Fatalf("the publish line does not match publishedRE: %s", line)
	}
	if m[2] != "lt_load_20261124.ragflow_lt_00000" {
		t.Errorf("table = %q", m[2])
	}
	if m[3] != "ft_content_rag_coarse" {
		t.Errorf("index = %q (watch matches index names)", m[3])
	}
	if m[5] != "256" {
		t.Errorf("rows = %q", m[5])
	}
	if m[6] != "42" {
		t.Errorf("chunk_id = %q", m[6])
	}
}

// TestWatchPollMatchesNamesAndParsesFields drives the runtime parser — the
// field split the watch actually fires on, not the regex — against the real
// log format, twice on one table (two indexes watch the same publish).
func TestWatchPollMatchesNamesAndParsesFields(t *testing.T) {
	dir := t.TempDir()
	log := filepath.Join(dir, "server.log")
	lines := []string{
		`{"ts":"x","msg":"before the publish"}`,
		`{"ts":"x","msg":"[FT] published source=record table=lt_load_20261124.ragflow_lt_00000 index=ft_content_rag_coarse base=ft_0000000000000380 rows=256 chunk_id=42 id=47"}`,
		`{"ts":"x","msg":"[FT] published source=record table=lt_load_20261124.ragflow_lt_00000 index=ft_content_rag_fine base=ft_0000000000000380 rows=256 chunk_id=43 id=48"}`,
		`{"ts":"x","msg":"after the publish"}`,
	}
	if err := os.WriteFile(log, []byte(strings.Join(lines, "\n")+"\n"), 0644); err != nil {
		t.Fatal(err)
	}
	w := newPublishWatch(log, []string{"ft_content_rag_coarse", "ft_content_rag_fine"})
	table, detail := w.poll()
	if table == "" {
		t.Fatal("poll() did not fire on the real publish lines")
	}
	if table != "lt_load_20261124.ragflow_lt_00000" {
		t.Errorf("table = %q", table)
	}
	if !strings.Contains(detail, "ft_content_rag_coarse") || !strings.Contains(detail, "ft_content_rag_fine") {
		t.Errorf("detail = %q (both same-table indexes must hit)", detail)
	}
	if !strings.Contains(detail, "256") {
		t.Errorf("detail = %q (rows must be parsed)", detail)
	}
	if table2, _ := w.poll(); table2 != "" {
		t.Errorf("a second poll re-fired on consumed lines: %q", table2)
	}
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

	// Only the spec indexes this phase has not completed yet. The pool runs
	// concurrently, so completion order is not index order: the state is a set
	// of indexes, never a high-water mark (`Run::queryDone`).
	pending := make([]int, 0, len(specs))
	for i := range specs {
		if r.queryDone == nil || !r.queryDone[i] {
			pending = append(pending, i)
		}
	}
	results := make([]Timed, len(specs))
	ran := make([]bool, len(specs))
	if len(pending) > 0 {
		jobs := make(chan int, len(pending))
		for _, i := range pending {
			jobs <- i
		}
		close(jobs)
		var workers sync.WaitGroup
		for _, client := range r.clients[:min(len(r.clients), len(pending))] {
			workers.Add(1)
			go func() {
				defer workers.Done()
				for i := range jobs {
					started := time.Now()
					rows, err := client.RunQuery(ctx, specs[i])
					// Distinct indexes, so the writes do not race each other.
					results[i] = Timed{Kind: specs[i].Kind, Rows: rows, Err: err, Latency: time.Since(started)}
					ran[i] = true
				}
			}()
		}
		workers.Wait()
	}
	// Merge the successes **before** the caller looks at the errors: a
	// generation that was cut off mid-phase still ran the queries it answered,
	// and the reconnect must not pay for them again.
	for i, tm := range results {
		if ran[i] && tm.Err == nil {
			r.queryDone[i] = true
		}
	}
	out := make([]Timed, 0, len(pending))
	for _, i := range pending {
		if ran[i] {
			out = append(out, results[i])
		}
	}
	return out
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
