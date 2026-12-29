package infinity

import (
	"strings"
	"testing"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

func TestFusionMatchTensorMultiVectorBudgetRerank(t *testing.T) {
	qb := NewQueryBuilder()
	res, err := qb.Fusion("match_tensor", 10, map[string]interface{}{
		"field":         "q_multivector",
		"query_tensor":  [][]float64{{1.0, 0.5}, {0.2, -0.3}},
		"budget_rerank": true,
		"k_candidates":  100,
		"alpha":         0,
		"beta":          200,
		"topn":          999, // must be ignored in favour of the topn argument
	})
	if err != nil {
		t.Fatalf("Fusion returned error: %v", err)
	}
	if res != qb {
		t.Fatalf("expected the same QueryBuilder back")
	}
	if qb.search == nil || len(qb.search.FusionExprs) != 1 {
		t.Fatalf("expected exactly one fusion expr, got %+v", qb.search)
	}
	fusionExpr := qb.search.FusionExprs[0]
	if fusionExpr.OptionalMatchTensorExpr != nil {
		t.Fatalf("expected OptionalMatchTensorExpr to be nil for 2-D query_tensor")
	}
	opts := fusionExpr.OptionsText
	for _, want := range []string{
		"column_name=q_multivector",
		"search_tensor=[[1,0.5],[0.2,-0.3]]",
		"tensor_data_type=float",
		"match_method=MaxSim",
		"budget_rerank=true",
		"k_candidates=100",
		"alpha=0",
		"beta=200",
		"topn=10",
	} {
		if !strings.Contains(opts, want) {
			t.Errorf("OptionsText %q missing %q", opts, want)
		}
	}
	if strings.Contains(opts, "topn=999") || strings.Count(opts, "topn=") != 1 {
		t.Errorf("topn from params was not ignored cleanly: %q", opts)
	}
}

func TestFusionMatchTensorMultiVectorFloat32AndCustomOptions(t *testing.T) {
	qb := NewQueryBuilder()
	_, err := qb.Fusion("match_tensor", 5, map[string]interface{}{
		"column_name":   "mv_col",
		"query_tensor":  [][]float32{{1.0, 2.0}, {3.0, 4.0}},
		"element_type":  "double",
		"match_method":  "dot",
		"options_text":  "budget_rerank=true;k_candidates=50",
		"alpha":         0.25,
		"custom_scalar": "xyz",
	})
	if err != nil {
		t.Fatalf("Fusion returned error: %v", err)
	}
	opts := qb.search.FusionExprs[0].OptionsText
	for _, want := range []string{
		"column_name=mv_col",
		"search_tensor=[[1,2],[3,4]]",
		"tensor_data_type=double",
		"match_method=dot",
		"budget_rerank=true;k_candidates=50",
		"alpha=0.25",
		"custom_scalar=xyz",
		"topn=5",
	} {
		if !strings.Contains(opts, want) {
			t.Errorf("OptionsText %q missing %q", opts, want)
		}
	}
}

func TestFusionMatchTensorInvalidParams(t *testing.T) {
	cases := []struct {
		name   string
		params map[string]interface{}
	}{
		{"nil params", nil},
		{"empty 2d tensor", map[string]interface{}{"field": "t", "query_tensor": [][]float64{}}},
		{"empty row", map[string]interface{}{"field": "t", "query_tensor": [][]float64{{1.0}, {}}}},
		{"missing field", map[string]interface{}{"query_tensor": [][]float64{{1.0}}}},
		{"quote in extra value", map[string]interface{}{"field": "t", "query_tensor": [][]float64{{1.0}}, "options": "a'b"}},
		{"semicolon in extra value", map[string]interface{}{"field": "t", "query_tensor": [][]float64{{1.0}}, "options": "a;b"}},
		{"quote in extra key", map[string]interface{}{"field": "t", "query_tensor": [][]float64{{1.0}}, "a'b": 1}},
		{"quote in options_text only", map[string]interface{}{"options_text": "column_name=a'b"}},
		{"semicolon in extra with 2d tensor", map[string]interface{}{"field": "t", "query_tensor": [][]float64{{1.0}}, "note": "x;y"}},
		{"unsupported query_tensor type", map[string]interface{}{"field": "t", "query_tensor": "bad"}},
		{"neither tensor nor options_text", map[string]interface{}{"field": "t"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			qb := NewQueryBuilder()
			if _, err := qb.Fusion("match_tensor", 10, tc.params); err == nil {
				t.Fatalf("expected error, got nil")
			}
		})
	}
}

func TestFusionMatchTensorOptionsTextPassThrough(t *testing.T) {
	qb := NewQueryBuilder()
	_, err := qb.Fusion("match_tensor", 7, map[string]interface{}{
		"options_text": "column_name=q_multivector;search_tensor=[[1.0,0.0]];tensor_data_type=float;match_method=MaxSim;budget_rerank=true;k_candidates=100",
	})
	if err != nil {
		t.Fatalf("Fusion returned error: %v", err)
	}
	fe := qb.search.FusionExprs[0]
	if fe.OptionalMatchTensorExpr != nil {
		t.Fatalf("expected nil OptionalMatchTensorExpr")
	}
	want := "column_name=q_multivector;search_tensor=[[1.0,0.0]];tensor_data_type=float;match_method=MaxSim;budget_rerank=true;k_candidates=100;topn=7"
	if fe.OptionsText != want {
		t.Fatalf("OptionsText = %q, want %q", fe.OptionsText, want)
	}
}

func TestFusionMatchTensorLegacyVEC(t *testing.T) {
	qb := NewQueryBuilder()
	_, err := qb.Fusion("match_tensor", 10, map[string]interface{}{
		"field":        "q_multivector",
		"query_tensor": Float32Vector{1.0, 0.5, 0.2},
	})
	if err != nil {
		t.Fatalf("legacy VEC Fusion returned error: %v", err)
	}
	fe := qb.search.FusionExprs[0]
	if fe.OptionalMatchTensorExpr == nil {
		t.Fatalf("expected OptionalMatchTensorExpr to be set for VEC")
	}
	if fe.OptionalMatchTensorExpr.ColumnExpr.ColumnName[0] != "q_multivector" {
		t.Fatalf("unexpected column name: %+v", fe.OptionalMatchTensorExpr.ColumnExpr)
	}
	if fe.OptionsText != "topn=10" {
		t.Fatalf("OptionsText = %q, want topn=10", fe.OptionsText)
	}
}

func TestMultiVectorAndSparseParseDataType(t *testing.T) {
	mv, err := parseDataType("multivector,64,float")
	if err != nil {
		t.Fatalf("parseDataType multivector error: %v", err)
	}
	if mv.LogicType != thriftapi.LogicType_MultiVector {
		t.Fatalf("LogicType = %v, want LogicType_MultiVector", mv.LogicType)
	}
	if mv.PhysicalType == nil || mv.PhysicalType.EmbeddingType == nil ||
		mv.PhysicalType.EmbeddingType.Dimension != 64 ||
		mv.PhysicalType.EmbeddingType.ElementType != thriftapi.ElementType_ElementFloat32 {
		t.Fatalf("unexpected multivector physical type: %+v", mv.PhysicalType)
	}

	sp, err := parseDataType("sparse,50370,float,int32")
	if err != nil {
		t.Fatalf("parseDataType sparse error: %v", err)
	}
	if sp.LogicType != thriftapi.LogicType_Sparse {
		t.Fatalf("LogicType = %v, want LogicType_Sparse", sp.LogicType)
	}
	if sp.PhysicalType == nil || sp.PhysicalType.SparseType == nil ||
		sp.PhysicalType.SparseType.Dimension != 50370 ||
		sp.PhysicalType.SparseType.ElementType != thriftapi.ElementType_ElementFloat32 ||
		sp.PhysicalType.SparseType.IndexType != thriftapi.ElementType_ElementInt32 {
		t.Fatalf("unexpected sparse physical type: %+v", sp.PhysicalType)
	}
}

func TestBuildColumnDefsTypeOptions(t *testing.T) {
	defs, err := buildColumnDefs(TableSchema{
		{Name: "mv", DataType: "multivector,64,float", TypeOptions: "STORAGE=SCALAR_U8, MIN=-1, MAX=1", Comment: "user comment"},
		{Name: "sp", DataType: "sparse,50370,float,int32", TypeOptions: "SORTED"},
		{Name: "plain", DataType: "varchar", Comment: "keep me"},
	})
	if err != nil {
		t.Fatalf("buildColumnDefs error: %v", err)
	}
	if defs[0].Comment != "infinity:type_options=STORAGE=SCALAR_U8, MIN=-1, MAX=1" {
		t.Fatalf("unexpected col 0 comment: %q", defs[0].Comment)
	}
	if defs[1].Comment != "infinity:type_options=SORTED" {
		t.Fatalf("unexpected col 1 comment: %q", defs[1].Comment)
	}
	if defs[2].Comment != "keep me" {
		t.Fatalf("plain column comment changed: %q", defs[2].Comment)
	}
}
