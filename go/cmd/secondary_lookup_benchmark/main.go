package main

import (
	"flag"
	"fmt"
	"log"
	"time"

	infinity "github.com/infiniflow/infinity-go-sdk"
	"github.com/infiniflow/infinity-go-sdk/internal/benchutil"
)

func insertBatches(tbl *infinity.Table, start, count int) error {
	return benchutil.InsertBenchRows(tbl, start, count)
}

func timeit(label string, fn func() error) float64 {
	elapsed := benchutil.Timed(label, fn)
	fmt.Printf("SEC %s %.6f\n", label, elapsed)
	return elapsed
}

func fatalIf(err error, format string, args ...interface{}) {
	if err != nil {
		log.Fatalf(format, args...)
	}
}

func warmup(label string, fn func() error) {
	if err := fn(); err != nil {
		log.Fatalf("warmup %s: %v", label, err)
	}
}

func runPointQueries(tbl *infinity.Table, points int) error {
	for i := 0; i < points; i++ {
		if _, err := tbl.Output([]string{"id"}).Filter(fmt.Sprintf("score = %.1f", float64(i%1000))).ToResult(); err != nil {
			return err
		}
	}
	return nil
}

func runRangeQueries(tbl *infinity.Table, ranges int) error {
	for i := 0; i < ranges; i++ {
		lo := float64(i % 900)
		if _, err := tbl.Output([]string{"id"}).Filter(fmt.Sprintf("score >= %.1f and score < %.1f", lo, lo+10)).ToResult(); err != nil {
			return err
		}
	}
	return nil
}

func runVarcharPointQueries(tbl *infinity.Table, points, rows int) error {
	for i := 0; i < points; i++ {
		if _, err := tbl.Output([]string{"id"}).Filter(fmt.Sprintf("name = 'n-%d'", (i*7)%rows)).ToResult(); err != nil {
			return err
		}
	}
	return nil
}

func runUniquePointQueries(tbl *infinity.Table, points int) error {
	for i := 0; i < points; i++ {
		if _, err := tbl.Output([]string{"id", "name"}).Filter(fmt.Sprintf("id = %d", i*499)).ToResult(); err != nil {
			return err
		}
	}
	return nil
}

func dumpNamedIndexes(tbl *infinity.Table, names []string) {
	for _, name := range names {
		if _, err := tbl.DumpIndex(name); err != nil {
			log.Fatalf("dump index %s: %v", name, err)
		}
	}
}

func dropNamedIndexes(tbl *infinity.Table, names []string) {
	for _, name := range names {
		if _, err := tbl.DropIndex(name, infinity.ConflictTypeError); err != nil {
			log.Fatalf("drop index %s: %v", name, err)
		}
	}
}

func main() {
	hostFlag := flag.String("host", "127.0.0.1", "server host")
	portFlag := flag.Int("port", 23817, "server port")
	rowsFlag := flag.Int("rows", benchutil.EnvInt("SEC_ROWS", 100000), "number of rows")
	pointsFlag := flag.Int("points", benchutil.EnvInt("SEC_POINTS", 200), "number of point queries")
	rangesFlag := flag.Int("ranges", benchutil.EnvInt("SEC_RANGES", 100), "number of range queries")
	flag.Parse()

	rows := *rowsFlag
	points := *pointsFlag
	ranges := *rangesFlag

	conn, db := benchutil.ConnectOrFatal(*hostFlag, *portFlag, true)
	defer func() { _, _ = conn.Disconnect() }()

	_, err := db.DropTable("sec_bench", infinity.ConflictTypeIgnore)
	fatalIf(err, "drop table: %v", err)
	tbl, err := db.CreateTable("sec_bench", benchutil.BenchRowSchema(), infinity.ConflictTypeError)
	fatalIf(err, "create table: %v", err)

	timeit("insert", func() error { return insertBatches(tbl, 0, rows) })
	err = conn.FlushData()
	fatalIf(err, "flush: %v", err)
	time.Sleep(1 * time.Second)

	point := func() error { return runPointQueries(tbl, points) }
	rangeQ := func() error { return runRangeQueries(tbl, ranges) }
	varcharPoint := func() error { return runVarcharPointQueries(tbl, points, rows) }
	uniquePoint := func() error { return runUniquePointQueries(tbl, points) }

	warmup("noindex_point", point)
	timeit("noindex_point", point)
	warmup("noindex_range", rangeQ)
	timeit("noindex_range", rangeQ)

	timeit("build_score", func() error {
		_, err := tbl.CreateIndex("idx_score", infinity.NewIndexInfo("score", infinity.IndexTypeSecondary, nil), infinity.ConflictTypeError, "")
		return err
	})
	timeit("build_name", func() error {
		_, err := tbl.CreateIndex("idx_name", infinity.NewIndexInfo("name", infinity.IndexTypeSecondary, nil), infinity.ConflictTypeError, "")
		return err
	})
	timeit("build_id", func() error {
		_, err := tbl.CreateIndex("idx_id", infinity.NewIndexInfo("id", infinity.IndexTypeSecondary, nil), infinity.ConflictTypeError, "")
		return err
	})

	// Seal the three indexes before timing lookups. Intent: both engines must
	// be measured on the sealed shape - the reference writes the chunk inside
	// `CREATE INDEX`, this engine only in a `DumpMemIndex` transaction
	// (`FLUSH DATA` is a checkpoint). Skipping it would time this engine's
	// memory tails, where a lock gates every lookup.
	indexNames := []string{"idx_score", "idx_name", "idx_id"}
	dumpNamedIndexes(tbl, indexNames)

	warmup("index_unique_point", uniquePoint)
	timeit("index_unique_point", uniquePoint)
	warmup("index_point", point)
	timeit("index_point", point)
	warmup("index_range", rangeQ)
	timeit("index_range", rangeQ)
	warmup("index_varchar_point", varcharPoint)
	timeit("index_varchar_point", varcharPoint)

	timeit("insert_with_index", func() error { return insertBatches(tbl, rows, 20000) })
	timeit("update_with_index", func() error {
		_, err := tbl.Update("id >= 0 and id < 5000", map[string]interface{}{"score": 1234.0})
		return err
	})
	timeit("delete_with_index", func() error {
		_, err := tbl.Delete("score = 1234.0")
		return err
	})

	dropNamedIndexes(tbl, indexNames)
	timeit("update_noindex", func() error {
		_, err := tbl.Update("id >= 20000 and id < 25000", map[string]interface{}{"score": 777.0})
		return err
	})
	timeit("delete_noindex", func() error {
		_, err := tbl.Delete("score = 777.0")
		return err
	})

	err = conn.FlushData()
	fatalIf(err, "flush: %v", err)
}
