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
	args := flag.Args()
	host = *hostFlag
	port = *portFlag
	rows = *rowsFlag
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
	return
}
