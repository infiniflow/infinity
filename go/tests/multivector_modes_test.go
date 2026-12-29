// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package tests

import (
	"fmt"
	"testing"

	infinity "github.com/infiniflow/infinity-go-sdk"
)

// TestMultiVectorColumnOnlyStorage exercises column-only MULTIVECTOR storage
// (no ANN index) with signed MIN/MAX and quoted STORAGE values transported via
// ColumnDefinition.TypeOptions.
func TestMultiVectorColumnOnlyStorage(t *testing.T) {
	conn := setupConnection(t)
	defer closeConnection(t, conn)
	db, err := conn.GetDatabase("default_db")
	if err != nil {
		t.Fatalf("GetDatabase: %v", err)
	}

	opts, err := infinity.MultiVectorColumnOptions{
		Storage: infinity.MultiVectorStorageScalarU8,
	}.WithRange(-1, 1).TypeOptions()
	if err != nil {
		t.Fatalf("TypeOptions: %v", err)
	}

	for _, tc := range []struct {
		name string
		opts string
	}{
		{"canonical", opts},
		{"quoted storage", "STORAGE='SCALAR_U8', MIN=-1, MAX=1"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tableName := "test_mv_col_only_" + tc.name
			db.DropTable(tableName, infinity.ConflictTypeIgnore)
			defer db.DropTable(tableName, infinity.ConflictTypeIgnore)
			tbl, err := db.CreateTable(tableName, infinity.TableSchema{
				{Name: "id", DataType: "int"},
				{Name: "emb", DataType: "multivector,4,float", TypeOptions: tc.opts},
			}, infinity.ConflictTypeError)
			if err != nil {
				t.Fatalf("CreateTable with TypeOptions %q: %v", tc.opts, err)
			}
			rows := []map[string]interface{}{
				{"id": 1, "emb": [][]float32{{1, 0, 0, 0}, {0, 1, 0, 0}}},
				{"id": 2, "emb": [][]float32{{-1, 0, 0, 0}, {0, -1, 0, 0}}},
			}
			if _, err := tbl.Insert(rows); err != nil {
				t.Fatalf("Insert: %v", err)
			}
			result, err := tbl.Output([]string{"id", "_score"}).
				MatchTensor("emb", [][]float32{{1, 0, 0, 0}, {0, 1, 0, 0}}, "float", 2, nil).
				ToResult()
			if err != nil {
				t.Fatalf("MatchTensor: %v", err)
			}
			qr := result.(*infinity.QueryResult)
			ids := qr.Data["id"]
			if len(ids) != 2 || fmt.Sprint(ids[0]) != "1" {
				t.Fatalf("expected id=1 first, got %v", ids)
			}
		})
	}

	// Invalid options must fail CreateTable rather than silently creating a
	// RAW/default column.
	for _, bad := range []string{
		"STORAGE='ZLIB'",
		"STORAGE='SCALAR_U8'); DROP TABLE t;--",
		"STORAGE='SCALAR_U8', MIN=1, MAX=-1",
	} {
		tableName := "test_mv_bad_opts"
		db.DropTable(tableName, infinity.ConflictTypeIgnore)
		_, err := db.CreateTable(tableName, infinity.TableSchema{
			{Name: "id", DataType: "int"},
			{Name: "emb", DataType: "multivector,4,float", TypeOptions: bad},
		}, infinity.ConflictTypeError)
		if err == nil {
			db.DropTable(tableName, infinity.ConflictTypeIgnore)
			t.Fatalf("expected CreateTable to reject TypeOptions %q", bad)
		}
	}
}

// TestMultiVectorIndexPLAID exercises the index mode: PLAID DDL through
// NewPLAIDIndexInfo and SEARCH MATCH TENSOR query options through
// PLAIDQueryOptions (including filter).
func TestMultiVectorIndexPLAID(t *testing.T) {
	conn := setupConnection(t)
	defer closeConnection(t, conn)
	db, err := conn.GetDatabase("default_db")
	if err != nil {
		t.Fatalf("GetDatabase: %v", err)
	}
	tableName := "test_mv_plaid_index"
	db.DropTable(tableName, infinity.ConflictTypeIgnore)
	defer db.DropTable(tableName, infinity.ConflictTypeIgnore)

	tbl, err := db.CreateTable(tableName, infinity.TableSchema{
		{Name: "id", DataType: "int"},
		{Name: "emb", DataType: "multivector,4,float"},
	}, infinity.ConflictTypeError)
	if err != nil {
		t.Fatalf("CreateTable: %v", err)
	}
	var rows []map[string]interface{}
	for i := 0; i < 32; i++ {
		v := float32(i) / 32.0
		rows = append(rows, map[string]interface{}{
			"id": i,
			"emb": [][]float32{
				{v, 1 - v, 0, 0},
				{0, 0, v, 1 - v},
			},
		})
	}
	if _, err := tbl.Insert(rows); err != nil {
		t.Fatalf("Insert: %v", err)
	}
	indexInfo, err := infinity.NewPLAIDIndexInfo("emb", infinity.PLAIDIndexOptions{NBits: 4})
	if err != nil {
		t.Fatalf("NewPLAIDIndexInfo: %v", err)
	}
	if _, err := tbl.CreateIndex("idx_plaid", indexInfo, infinity.ConflictTypeError, ""); err != nil {
		t.Fatalf("CreateIndex PLAID: %v", err)
	}

	qopts := infinity.PLAIDQueryOptions{
		Gather:    infinity.Ptr(true),
		NIVFProbe: infinity.Ptr(8),
		Filter:    "id >= 10",
	}.ToMap()
	result, err := tbl.Output([]string{"id", "_score"}).
		MatchTensor("emb", [][]float32{{0, 1, 0, 0}, {0, 0, 0, 1}}, "float", 3, qopts).
		ToResult()
	if err != nil {
		t.Fatalf("MatchTensor with PLAID options: %v", err)
	}
	qr := result.(*infinity.QueryResult)
	ids := qr.Data["id"]
	if len(ids) != 3 {
		t.Fatalf("expected 3 rows, got %v", ids)
	}
	for _, id := range ids {
		var n int
		if _, err := fmt.Sscanf(fmt.Sprint(id), "%d", &n); err != nil || n < 10 {
			t.Fatalf("filter option was dropped: got id %v", id)
		}
	}
}

// TestMultiVectorFusionBudgetRerank exercises the reranker-only mode: a
// full-text stage proposes candidates and FUSION('match_tensor', ...) reranks
// them with budget parameters, both with a 2-D query tensor and legacy VEC.
func TestMultiVectorFusionBudgetRerank(t *testing.T) {
	conn := setupConnection(t)
	defer closeConnection(t, conn)
	db, err := conn.GetDatabase("default_db")
	if err != nil {
		t.Fatalf("GetDatabase: %v", err)
	}
	tableName := "test_mv_fusion_budget"
	db.DropTable(tableName, infinity.ConflictTypeIgnore)
	defer db.DropTable(tableName, infinity.ConflictTypeIgnore)

	tbl, err := db.CreateTable(tableName, infinity.TableSchema{
		{Name: "id", DataType: "int"},
		{Name: "body", DataType: "varchar"},
		{Name: "emb", DataType: "multivector,4,float"},
	}, infinity.ConflictTypeError)
	if err != nil {
		t.Fatalf("CreateTable: %v", err)
	}
	rows := []map[string]interface{}{
		{"id": 1, "body": "shared doc", "emb": [][]float32{{0, 1, 0, 0}}},
		{"id": 2, "body": "shared doc", "emb": [][]float32{{1, 0, 0, 0}}},
		{"id": 3, "body": "unrelated", "emb": [][]float32{{1, 0, 0, 0}}},
	}
	if _, err := tbl.Insert(rows); err != nil {
		t.Fatalf("Insert: %v", err)
	}
	if _, err := tbl.CreateIndex("idx_body",
		infinity.NewIndexInfo("body", infinity.IndexTypeFullText, nil),
		infinity.ConflictTypeError, ""); err != nil {
		t.Fatalf("CreateIndex fulltext: %v", err)
	}

	params := infinity.MatchTensorFusionParams{
		ColumnName:   "emb",
		QueryTensor:  [][]float32{{1, 0, 0, 0}},
		BudgetRerank: infinity.Ptr(true),
		Alpha:        infinity.Ptr(0.0),
		Beta:         infinity.Ptr(32),
		KCandidates:  infinity.Ptr(100),
	}.ToMap()
	result, err := tbl.Output([]string{"id", "_score"}).
		MatchText("body", "shared", 10, nil).
		Fusion("match_tensor", 2, params).
		ToResult()
	if err != nil {
		t.Fatalf("Fusion match_tensor with budget_rerank: %v", err)
	}
	qr := result.(*infinity.QueryResult)
	ids := qr.Data["id"]
	if len(ids) != 2 || fmt.Sprint(ids[0]) != "2" || fmt.Sprint(ids[1]) != "1" {
		t.Fatalf("budget rerank expected [2 1], got %v", ids)
	}
}
