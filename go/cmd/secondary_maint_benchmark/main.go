package main

import (
	"flag"
	"fmt"
	"log"

	infinity "github.com/infiniflow/infinity-go-sdk"
	"github.com/infiniflow/infinity-go-sdk/internal/benchutil"
)

const (
	batchSize   = 2000
	rowsPerStep = 5000
)

func timed(label string, fn func() error) {
	elapsed := benchutil.Timed(label, fn)
	fmt.Printf("MAINT %s %.6f  # %.1f us/row\n", label, elapsed, elapsed/float64(rowsPerStep)*1e6)
}

func main() {
	flags := benchutil.DefineSecondaryFlags("SEC_ROWS", 100000)
	flag.Parse()

	rows := *flags.Rows
	conn, db := benchutil.ConnectOrFatal(*flags.Host, *flags.Port, true)
	defer func() { _, _ = conn.Disconnect() }()

	if _, err := db.DropTable("sec_maint", infinity.ConflictTypeIgnore); err != nil {
		log.Fatalf("drop table: %v", err)
	}
	tbl, err := db.CreateTable("sec_maint", benchutil.BenchRowSchema(), infinity.ConflictTypeError)
	if err != nil {
		log.Fatalf("create table: %v", err)
	}

	if err := benchutil.InsertBenchRows(tbl, 0, rows); err != nil {
		log.Fatalf("insert: %v", err)
	}
	benchutil.FlushAndWait(conn)

	steps := []struct {
		label  string
		idx    string
		column string
	}{
		{"none", "", ""},
		{"score", "idx_score", "score"},
		{"score+name", "idx_name", "name"},
		{"score+name+id", "idx_id", "id"},
	}

	const marker = 5000.0
	for step, s := range steps {
		if s.idx != "" {
			if _, err := tbl.CreateIndex(s.idx, infinity.NewIndexInfo(s.column, infinity.IndexTypeSecondary, nil), infinity.ConflictTypeError, ""); err != nil {
				log.Fatalf("create index %s: %v", s.idx, err)
			}
			// Seal the index before the DML. Intent: both engines must be
			// measured on the sealed shape - the reference writes the chunk
			// inside `CREATE INDEX`, this engine only in a `DumpMemIndex`
			// transaction (`FLUSH DATA` is a checkpoint). Measured on a tail,
			// the maintenance cost would include this engine's lock instead.
			if _, err := tbl.DumpIndex(s.idx); err != nil {
				log.Fatalf("dump index %s: %v", s.idx, err)
			}
		}
		lo := step * rowsPerStep
		hi := lo + rowsPerStep
		value := marker + float64(step)
		timed("update_"+s.label, func() error {
			_, err := tbl.Update(fmt.Sprintf("id >= %d and id < %d", lo, hi), map[string]interface{}{"score": value})
			return err
		})
		timed("delete_"+s.label, func() error {
			_, err := tbl.Delete(fmt.Sprintf("score = %.1f", value))
			return err
		})
	}
}
