// Package benchutil shares the CLI and connection setup of the Go benchmark commands.
package benchutil

import (
	"flag"
	"fmt"
	"log"
	"os"
	"strconv"
	"time"

	infinity "github.com/infiniflow/infinity-go-sdk"
)

func connectDeadline(host string, port int, timeout time.Duration, verify bool) (*infinity.InfinityConnection, *infinity.Database, error) {
	deadline := time.Now().Add(timeout)
	for {
		conn, err := infinity.Connect(infinity.NetworkAddress{IP: host, Port: port})
		if err == nil {
			db, dbErr := conn.GetDatabase("default_db")
			if dbErr == nil {
				if !verify {
					return conn, db, nil
				}
				if _, listErr := db.ListTables(); listErr == nil {
					return conn, db, nil
				}
			}
			_, _ = conn.Disconnect()
		}
		if time.Now().After(deadline) {
			return nil, nil, fmt.Errorf("connect %s:%d failed: %w", host, port, err)
		}
		time.Sleep(1 * time.Second)
	}
}

// ConnectDeadline waits until a default_db handle is available.
func ConnectDeadline(host string, port int, timeout time.Duration) (*infinity.InfinityConnection, *infinity.Database, error) {
	return connectDeadline(host, port, timeout, false)
}

// ConnectDeadlineVerified additionally waits for a catalog listing to succeed.
func ConnectDeadlineVerified(host string, port int, timeout time.Duration) (*infinity.InfinityConnection, *infinity.Database, error) {
	return connectDeadline(host, port, timeout, true)
}

// EnvInt reads an integer environment override, exiting on an invalid value.
func EnvInt(key string, def int) int {
	v := os.Getenv(key)
	if v == "" {
		return def
	}
	n, err := strconv.Atoi(v)
	if err != nil {
		log.Fatalf("invalid %s=%q: %v", key, v, err)
	}
	return n
}

func parsePositional(args []string, host string, port, rows, queries int) (string, int, int, int) {
	if len(args) > 0 {
		host = args[0]
	}
	if len(args) > 1 {
		v, err := strconv.Atoi(args[1])
		if err != nil {
			log.Fatalf("invalid port %q: %v", args[1], err)
		}
		port = v
	}
	if len(args) > 2 {
		v, err := strconv.Atoi(args[2])
		if err != nil {
			log.Fatalf("invalid rows %q: %v", args[2], err)
		}
		rows = v
	}
	if len(args) > 3 {
		v, err := strconv.Atoi(args[3])
		if err != nil {
			log.Fatalf("invalid queries %q: %v", args[3], err)
		}
		queries = v
	}
	return host, port, rows, queries
}

// ParseArgs parses host/port/rows/queries flags and positional overrides.
func ParseArgs(rowsDefault, queriesDefault int) (host string, port, rows, queries int) {
	hostFlag := flag.String("host", "127.0.0.1", "server host")
	portFlag := flag.Int("port", 23917, "server port")
	rowsFlag := flag.Int("rows", rowsDefault, "number of rows")
	queriesFlag := flag.Int("queries", queriesDefault, "number of queries")
	flag.Parse()
	return parsePositional(flag.Args(), *hostFlag, *portFlag, *rowsFlag, *queriesFlag)
}

// ParseHostPortRows parses host/port/rows flags with positional overrides.
func ParseHostPortRows(rowsDefault int) (host string, port, rows int) {
	hostFlag := flag.String("host", "127.0.0.1", "server host")
	portFlag := flag.Int("port", 23917, "server port")
	rowsFlag := flag.Int("rows", rowsDefault, "number of rows")
	flag.Parse()
	host, port, rows, _ = parsePositional(flag.Args(), *hostFlag, *portFlag, *rowsFlag, 0)
	return
}

// BenchRowSchema is the shared secondary-benchmark table schema.
func BenchRowSchema() infinity.TableSchema {
	return infinity.TableSchema{
		{Name: "id", DataType: "int"},
		{Name: "name", DataType: "varchar"},
		{Name: "score", DataType: "double"},
	}
}

// InsertRows inserts rows in batches using makeRow for each row index.
func InsertRows(tbl *infinity.Table, rows, batch int, makeRow func(i int) map[string]interface{}) error {
	for start := 0; start < rows; start += batch {
		end := min(start+batch, rows)
		chunk := make([]map[string]interface{}, 0, end-start)
		for i := start; i < end; i++ {
			chunk = append(chunk, makeRow(i))
		}
		if _, err := tbl.Insert(chunk); err != nil {
			return err
		}
	}
	return nil
}

// InsertBenchRows inserts rows in batches of 2000 from start to start+count.
func InsertBenchRows(tbl *infinity.Table, start, count int) error {
	const batch = 2000
	rows := make([]int, count)
	for i := range rows {
		rows[i] = start + i
	}
	idx := 0
	return InsertRows(tbl, count, batch, func(int) map[string]interface{} {
		i := rows[idx]
		idx++
		return map[string]interface{}{
			"id":    i,
			"name":  fmt.Sprintf("n-%d", i),
			"score": float64(i % 1000),
		}
	})
}

// FlushAndWait flushes pending data and waits for background work to settle.
func FlushAndWait(conn *infinity.InfinityConnection) {
	if err := conn.FlushData(); err != nil {
		log.Fatalf("flush: %v", err)
	}
	time.Sleep(1 * time.Second)
}

// SecondaryFlags holds the shared host/port/rows command-line flags.
type SecondaryFlags struct {
	Host *string
	Port *int
	Rows *int
}

// DefineSecondaryFlags registers the shared secondary-benchmark flags.
func DefineSecondaryFlags(rowsEnv string, rowsDefault int) SecondaryFlags {
	return SecondaryFlags{
		Host: flag.String("host", "127.0.0.1", "server host"),
		Port: flag.Int("port", 23817, "server port"),
		Rows: flag.Int("rows", EnvInt(rowsEnv, rowsDefault), "number of rows"),
	}
}

// ConnectOrFatal waits for the server and exits on failure.
func ConnectOrFatal(host string, port int, verified bool) (*infinity.InfinityConnection, *infinity.Database) {
	conn, db, err := connectDeadline(host, port, 180*time.Second, verified)
	if err != nil {
		log.Fatal(err)
	}
	return conn, db
}

// Timed runs fn once, exiting on failure, and returns the elapsed seconds.
func Timed(label string, fn func() error) float64 {
	start := time.Now()
	if err := fn(); err != nil {
		log.Fatalf("%s: %v", label, err)
	}
	return time.Since(start).Seconds()
}

// ReportQueries times a fixed number of indexed queries and prints the report.
func ReportQueries(label string, queries int, run func(i int) error) {
	start := time.Now()
	for i := 0; i < queries; i++ {
		if err := run(i); err != nil {
			log.Fatalf("query %s: %v", label, err)
		}
	}
	elapsed := time.Since(start).Seconds()
	fmt.Printf("INDEX %s query %.6f\n", label, elapsed/float64(queries))
	fmt.Printf("INDEX %s query_total %.4f\n", label, elapsed)
}
