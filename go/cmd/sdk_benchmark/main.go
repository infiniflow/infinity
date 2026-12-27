package main

import (
	"fmt"
	"log"
	"os"
	"time"

	infinity "github.com/infiniflow/infinity-go-sdk"
	"github.com/infiniflow/infinity-go-sdk/internal/benchutil"
)

func main() {
	host, port, rows := benchutil.ParseHostPortRows(20000)

	conn, db, err := benchutil.ConnectDeadline(host, port, 120*time.Second)
	if err != nil {
		log.Fatal(err)
	}
	defer func() { _, _ = conn.Disconnect() }()

	if _, err := db.DropTable("bench_t", infinity.ConflictTypeIgnore); err != nil {
		log.Fatalf("drop table: %v", err)
	}
	tbl, err := db.CreateTable("bench_t", infinity.TableSchema{
		{Name: "id", DataType: "int"},
		{Name: "name", DataType: "varchar"},
	}, infinity.ConflictTypeError)
	if err != nil {
		log.Fatalf("create table: %v", err)
	}

	const batch = 1000
	batches := make([][]map[string]interface{}, 0, (rows+batch-1)/batch)
	for b := 0; b < rows; b += batch {
		end := b + batch
		if end > rows {
			end = rows
		}
		chunk := make([]map[string]interface{}, 0, end-b)
		for i := b; i < end; i++ {
			chunk = append(chunk, map[string]interface{}{
				"id":   i,
				"name": fmt.Sprintf("row-%d", i),
			})
		}
		batches = append(batches, chunk)
	}

	start := time.Now()
	for _, chunk := range batches {
		if _, err := tbl.Insert(chunk); err != nil {
			log.Fatalf("insert: %v", err)
		}
	}
	fmt.Printf("PHASE insert %.6f\n", time.Since(start).Seconds())

	start = time.Now()
	res, err := tbl.Output([]string{"id", "name"}).ToResult()
	elapsed := time.Since(start).Seconds()
	if err != nil {
		log.Fatalf("select all: %v", err)
	}
	fmt.Printf("PHASE select_all %.6f\n", elapsed)
	qr, ok := res.(*infinity.QueryResult)
	if !ok {
		log.Fatalf("unexpected result type: %T", res)
	}
	if got := len(qr.Data["id"]); got != rows {
		fmt.Fprintf(os.Stderr, "row count mismatch: %d != %d\n", got, rows)
		os.Exit(1)
	}

	start = time.Now()
	if _, err := tbl.Output([]string{"id"}).Filter(fmt.Sprintf("id = %d", rows-1)).ToResult(); err != nil {
		log.Fatalf("point filter: %v", err)
	}
	fmt.Printf("PHASE point_lookup %.6f\n", time.Since(start).Seconds())
}
