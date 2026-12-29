package infinity

import (
	"math"
	"strings"
	"testing"
)

func TestMultiVectorColumnOptionsTypeOptions(t *testing.T) {
	cases := []struct {
		name string
		opts MultiVectorColumnOptions
		want string
	}{
		{
			name: "default raw",
			opts: MultiVectorColumnOptions{},
			want: "STORAGE=RAW",
		},
		{
			name: "scalar u8 signed range",
			opts: MultiVectorColumnOptions{Storage: MultiVectorStorageScalarU8, Dimension: 64}.
				WithRange(-1, 1),
			want: "STORAGE=SCALAR_U8, MIN=-1, MAX=1",
		},
		{
			name: "scalar alias and fractional range",
			opts: MultiVectorColumnOptions{Storage: "u16"}.WithRange(-2.5, 3.5),
			want: "STORAGE=SCALAR_U16, MIN=-2.5, MAX=3.5",
		},
		{
			name: "ivfpq full options",
			opts: MultiVectorColumnOptions{Storage: "IVF_PQ", Dimension: 64}.
				WithSubspaces(8).WithBits(4).WithCoarseCentroids(32).
				WithNorms(true).WithTrainTokens(1024),
			want: "STORAGE=IVFPQ, SUBSPACES=8, BITS=4, COARSE_CENTROIDS=32, NORMS=TRUE, TRAIN_TOKENS=1024",
		},
		{
			name: "pq norms false",
			opts: MultiVectorColumnOptions{Storage: "product", Dimension: 128}.
				WithSubspaces(16).WithNorms(false),
			want: "STORAGE=PQ, SUBSPACES=16, NORMS=FALSE",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := tc.opts.TypeOptions()
			if err != nil {
				t.Fatalf("TypeOptions error: %v", err)
			}
			if got != tc.want {
				t.Fatalf("TypeOptions = %q, want %q", got, tc.want)
			}
			// The generated string must also survive a CreateTable column def.
			defs, err := buildColumnDefs(TableSchema{{
				Name: "mv", DataType: "multivector,64,float", TypeOptions: got,
			}})
			if err != nil {
				t.Fatalf("buildColumnDefs error: %v", err)
			}
			if defs[0].Comment != "infinity:type_options="+got {
				t.Fatalf("unexpected wire comment %q", defs[0].Comment)
			}
		})
	}
}

func TestMultiVectorColumnOptionsRejectsInvalid(t *testing.T) {
	cases := []struct {
		name string
		opts MultiVectorColumnOptions
	}{
		{"unknown storage", MultiVectorColumnOptions{Storage: "ZLIB"}},
		{"scalar range on raw", MultiVectorColumnOptions{}.WithRange(-1, 1)},
		{"scalar range on f16", MultiVectorColumnOptions{Storage: MultiVectorStorageF16}.WithRange(-1, 1)},
		{"min only", MultiVectorColumnOptions{Storage: MultiVectorStorageScalarU8, Min: Ptr(-1.0)}},
		{"min >= max", MultiVectorColumnOptions{Storage: MultiVectorStorageScalarU8}.WithRange(1, -1)},
		{"inf range", MultiVectorColumnOptions{Storage: MultiVectorStorageScalarU8}.WithRange(0, math.Inf(1))},
		{"pq options on f16", MultiVectorColumnOptions{Storage: MultiVectorStorageF16}.WithBits(8)},
		{"bad bits", MultiVectorColumnOptions{Storage: MultiVectorStoragePQ}.WithBits(5)},
		{"subspaces not dividing dim", MultiVectorColumnOptions{Storage: MultiVectorStoragePQ, Dimension: 64}.WithSubspaces(6)},
		{"coarse on pq", MultiVectorColumnOptions{Storage: MultiVectorStoragePQ}.WithCoarseCentroids(16)},
		{"coarse zero on ivfpq", MultiVectorColumnOptions{Storage: MultiVectorStorageIvfPQ}.WithCoarseCentroids(0)},
		{"train tokens zero", MultiVectorColumnOptions{Storage: MultiVectorStoragePQ}.WithTrainTokens(0)},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got, err := tc.opts.TypeOptions(); err == nil {
				t.Fatalf("expected error, got %q", got)
			}
		})
	}
}

func TestMultiVectorIndexInfoConstructors(t *testing.T) {
	plaid, err := NewPLAIDIndexInfo("emb", PLAIDIndexOptions{})
	if err != nil {
		t.Fatalf("NewPLAIDIndexInfo default error: %v", err)
	}
	if plaid.IndexType != IndexTypePLAID || plaid.TargetName != "emb" ||
		plaid.Params["nbits"] != "4" || plaid.Params["n_centroids"] != "0" {
		t.Fatalf("unexpected default PLAID index: %+v", plaid)
	}
	if _, ok := plaid.Params["colbertsar_mode"]; ok {
		t.Fatalf("default PLAID should not set colbertsar_mode")
	}

	colbert, err := NewPLAIDIndexInfo("emb", PLAIDIndexOptions{
		NBits: 8, NCentroids: 256, ColBERTSaRMode: true,
	})
	if err != nil {
		t.Fatalf("NewPLAIDIndexInfo colbertsar error: %v", err)
	}
	if colbert.Params["nbits"] != "8" || colbert.Params["n_centroids"] != "256" ||
		colbert.Params["colbertsar_mode"] != "true" {
		t.Fatalf("unexpected colbertsar PLAID index: %+v", colbert)
	}
	if _, err := NewPLAIDIndexInfo("emb", PLAIDIndexOptions{NBits: 3}); err == nil {
		t.Fatalf("expected error for nbits=3")
	}

	emvb, err := NewEMVBIndexInfo("emb", EMVBIndexOptions{})
	if err != nil {
		t.Fatalf("NewEMVBIndexInfo default error: %v", err)
	}
	if emvb.IndexType != IndexTypeEMVB || emvb.Params["pq_subspace_num"] != "1" ||
		emvb.Params["pq_subspace_bits"] != "8" {
		t.Fatalf("unexpected default EMVB index: %+v", emvb)
	}
	if _, err := NewEMVBIndexInfo("emb", EMVBIndexOptions{PQSubspaceBits: 6}); err == nil {
		t.Fatalf("expected error for pq_subspace_bits=6")
	}

	smve, err := NewSMVEIndexInfo("emb", SMVEIndexOptions{})
	if err != nil {
		t.Fatalf("NewSMVEIndexInfo default error: %v", err)
	}
	if smve.IndexType != IndexTypeSMVE || smve.Params["width"] != "2048" ||
		smve.Params["topk"] != "8" {
		t.Fatalf("unexpected default SMVE index: %+v", smve)
	}
	if _, err := NewSMVEIndexInfo("emb", SMVEIndexOptions{Width: -1}); err == nil {
		t.Fatalf("expected error for negative width")
	}
}

func TestMatchTensorPLAIDQueryOptions(t *testing.T) {
	opts := PLAIDQueryOptions{
		NIVFProbe:              Ptr(64),
		CentroidScoreThreshold: Ptr(-0.25),
		NDocsToScore:           Ptr(1000),
		NFullScores:            Ptr(200),
		Gather:                 Ptr(true),
		GatherPool:             Ptr(500),
		GatherAlpha:            Ptr(0.1),
		Filter:                 "id > 5",
	}.ToMap()
	qb := NewQueryBuilder()
	if _, err := qb.MatchTensor("emb", [][]float64{{1, 0}, {0, 1}}, "float", 10, opts); err != nil {
		t.Fatalf("MatchTensor error: %v", err)
	}
	expr := qb.GetSearch().MatchExprs[0].MatchTensorExpr
	got := expr.ExtraOptions
	for _, part := range []string{
		"topn=10",
		"plaid_n_ivf_probe=64",
		"plaid_centroid_score_threshold=-0.25",
		"plaid_n_doc_to_score=1000",
		"plaid_n_full_scores=200",
		"plaid_gather=TRUE",
		"plaid_gather_pool=500",
		"plaid_gather_alpha=0.1",
		"filter=id > 5",
	} {
		if !strings.Contains(got, part) {
			t.Errorf("ExtraOptions %q missing %q", got, part)
		}
	}
	if strings.Count(got, "topn=") != 1 {
		t.Errorf("duplicate topn in %q", got)
	}
	// The server's Thrift tensor reader ignores filter_expr and relies on the
	// filter option in extra_options.
	if expr.FilterExpr == nil {
		t.Errorf("expected FilterExpr to be set as well")
	}
	// Deterministic option ordering.
	if _, err := qb.MatchTensor("emb", []float64{1, 0}, "float", 10, opts); err != nil {
		t.Fatalf("second MatchTensor error: %v", err)
	}
	if qb.GetSearch().MatchExprs[1].MatchTensorExpr.ExtraOptions != got {
		t.Fatalf("non-deterministic option order")
	}
	// Flattened 2-D query keeps every token.
	if len(expr.EmbeddingData.F64ArrayValue) != 4 {
		t.Fatalf("expected 4 floats, got %v", expr.EmbeddingData.F64ArrayValue)
	}
}

func TestMatchTensorValidation(t *testing.T) {
	cases := []struct {
		name    string
		topn    int
		data    interface{}
		options map[string]string
	}{
		{"zero topn", 0, []float64{1, 0}, nil},
		{"empty query", 10, [][]float64{}, nil},
		{"empty row", 10, [][]float64{{1}, {}}, nil},
		{"bad filter", 10, []float64{1, 0}, map[string]string{"filter": "id >"}},
		{"semicolon injection", 10, []float64{1, 0}, map[string]string{"plaid_gather": "true;topn=999"}},
		{"bad option key", 10, []float64{1, 0}, map[string]string{"a;b": "1"}},
		{"invalid extra topn", 10, []float64{1, 0}, map[string]string{"topn": "-1"}},
		{"extra topn too large", 10, []float64{1, 0}, map[string]string{"topn": "100000000"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			qb := NewQueryBuilder()
			if _, err := qb.MatchTensor("emb", tc.data, "float", tc.topn, tc.options); err == nil {
				t.Fatalf("expected error")
			}
		})
	}
}

func TestMatchTensorFusionParamsBudgetRerank(t *testing.T) {
	params := MatchTensorFusionParams{
		ColumnName:   "emb",
		QueryTensor:  [][]float32{{1, 0}, {0, 1}},
		BudgetRerank: Ptr(true),
		Alpha:        Ptr(0.2),
		Beta:         Ptr(32),
		KCandidates:  Ptr(100),
	}.ToMap()
	qb := NewQueryBuilder()
	if _, err := qb.Fusion("match_tensor", 10, params); err != nil {
		t.Fatalf("Fusion error: %v", err)
	}
	opts := qb.GetSearch().FusionExprs[0].OptionsText
	for _, part := range []string{
		"column_name=emb",
		"search_tensor=[[1,0],[0,1]]",
		"budget_rerank=TRUE",
		"alpha=0.2",
		"beta=32",
		"k_candidates=100",
		"topn=10",
	} {
		if !strings.Contains(opts, part) {
			t.Errorf("OptionsText %q missing %q", opts, part)
		}
	}
}

func TestFusionLegacyVECBudgetRerank(t *testing.T) {
	qb := NewQueryBuilder()
	if _, err := qb.Fusion("match_tensor", 5, map[string]interface{}{
		"field":         "emb",
		"query_tensor":  Float32Vector{1.0, 0.5},
		"budget_rerank": "true",
		"alpha":         0.1,
		"beta":          16,
		"k_candidates":  50,
	}); err != nil {
		t.Fatalf("Fusion legacy VEC error: %v", err)
	}
	fe := qb.GetSearch().FusionExprs[0]
	if fe.OptionalMatchTensorExpr == nil {
		t.Fatalf("expected OptionalMatchTensorExpr for VEC")
	}
	opts := fe.OptionsText
	for _, part := range []string{
		"topn=5", "budget_rerank=true", "alpha=0.1", "beta=16", "k_candidates=50",
	} {
		if !strings.Contains(opts, part) {
			t.Errorf("OptionsText %q missing %q", opts, part)
		}
	}
}

func TestFusionBudgetParamValidation(t *testing.T) {
	for _, tc := range []map[string]interface{}{
		{"field": "emb", "query_tensor": [][]float64{{1}}, "budget_rerank": "maybe"},
		{"field": "emb", "query_tensor": [][]float64{{1}}, "alpha": "nope"},
		{"field": "emb", "query_tensor": [][]float64{{1}}, "beta": -1},
		{"field": "emb", "query_tensor": [][]float64{{1}}, "k_candidates": "abc"},
		{"field": "emb", "query_tensor": Float32Vector{1}, "budget_rerank": "maybe"},
	} {
		qb := NewQueryBuilder()
		if _, err := qb.Fusion("match_tensor", 10, tc); err == nil {
			t.Fatalf("expected error for %v", tc)
		}
	}
}
