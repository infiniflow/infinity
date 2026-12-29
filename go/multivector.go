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

package infinity

import (
	"fmt"
	"math"
	"strconv"
	"strings"
)

// Ptr returns a pointer to v, for optional fields in the multivector option
// structs (for example Alpha: infinity.Ptr(0.2)).
func Ptr[T any](v T) *T { return &v }

// MultiVectorStorage is the compact column codec of a `MULTIVECTOR` column
// (rust_engine/docs/MULTIVECTOR.md §1). Its zero value is the reference-compatible
// `RAW` layout.
type MultiVectorStorage string

const (
	MultiVectorStorageRaw       MultiVectorStorage = "RAW"
	MultiVectorStorageF16       MultiVectorStorage = "F16"
	MultiVectorStorageBF16      MultiVectorStorage = "BF16"
	MultiVectorStorageScalarU8  MultiVectorStorage = "SCALAR_U8"
	MultiVectorStorageScalarU16 MultiVectorStorage = "SCALAR_U16"
	MultiVectorStoragePQ        MultiVectorStorage = "PQ"
	MultiVectorStorageIvfPQ     MultiVectorStorage = "IVFPQ"
)

func canonicalMultiVectorStorage(s string) (MultiVectorStorage, error) {
	switch strings.ToUpper(strings.TrimSpace(s)) {
	case "", "RAW":
		return MultiVectorStorageRaw, nil
	case "F16", "FP16", "FLOAT16":
		return MultiVectorStorageF16, nil
	case "BF16", "BFLOAT16":
		return MultiVectorStorageBF16, nil
	case "SCALAR_U8", "U8", "INT8":
		return MultiVectorStorageScalarU8, nil
	case "SCALAR_U16", "U16", "INT16":
		return MultiVectorStorageScalarU16, nil
	case "PQ", "PRODUCT", "PRODUCT_QUANTIZATION":
		return MultiVectorStoragePQ, nil
	case "IVFPQ", "IVF_PQ":
		return MultiVectorStorageIvfPQ, nil
	default:
		return "", NewInfinityException(int(ErrorCodeInvalidParameterValue),
			fmt.Sprintf("invalid MULTIVECTOR STORAGE %q", s))
	}
}

// MultiVectorColumnOptions builds the inner text of a column-level
// `WITH (...)` clause for a `MULTIVECTOR` column (column-only storage mode).
// Assign the result of TypeOptions() to ColumnDefinition.TypeOptions so the
// server receives the declared codec with the column definition.
//
//	opts := infinity.MultiVectorColumnOptions{
//	    Storage: infinity.MultiVectorStorageScalarU8,
//	}.WithRange(-1, 1)
//	typeOptions, err := opts.TypeOptions()
//	schema := infinity.TableSchema{{
//	    Name: "emb", DataType: "multivector,64,float", TypeOptions: typeOptions,
//	}}
type MultiVectorColumnOptions struct {
	// Dimension, if non-zero, is checked against SUBSPACES (dim % SUBSPACES == 0).
	Dimension       int
	Storage         MultiVectorStorage
	Min             *float64
	Max             *float64
	Subspaces       *int
	Bits            *int
	CoarseCentroids *int
	Norms           *bool
	TrainTokens     *int
}

func (o MultiVectorColumnOptions) WithRange(min, max float64) MultiVectorColumnOptions {
	o.Min = &min
	o.Max = &max
	return o
}

func (o MultiVectorColumnOptions) WithSubspaces(n int) MultiVectorColumnOptions {
	o.Subspaces = &n
	return o
}

func (o MultiVectorColumnOptions) WithBits(bits int) MultiVectorColumnOptions {
	o.Bits = &bits
	return o
}

func (o MultiVectorColumnOptions) WithCoarseCentroids(n int) MultiVectorColumnOptions {
	o.CoarseCentroids = &n
	return o
}

func (o MultiVectorColumnOptions) WithNorms(enabled bool) MultiVectorColumnOptions {
	o.Norms = &enabled
	return o
}

func (o MultiVectorColumnOptions) WithTrainTokens(n int) MultiVectorColumnOptions {
	o.TrainTokens = &n
	return o
}

// TypeOptions renders the canonical `KEY=VALUE, ...` options accepted by both
// the SDK transport and the server's MULTIVECTOR codec parser. Signed numbers
// (e.g. MIN=-1) are preserved; no option is silently dropped.
func (o MultiVectorColumnOptions) TypeOptions() (string, error) {
	invalid := func(msg string) (string, error) {
		return "", NewInfinityException(int(ErrorCodeInvalidParameterValue), msg)
	}
	storage, err := canonicalMultiVectorStorage(string(o.Storage))
	if err != nil {
		return "", err
	}
	parts := []string{"STORAGE=" + string(storage)}

	hasRange := o.Min != nil || o.Max != nil
	if hasRange {
		if !storage.isScalar() {
			return invalid("MIN/MAX are only valid for SCALAR_U8 and SCALAR_U16")
		}
		if o.Min == nil || o.Max == nil {
			return invalid("MIN and MAX must be set together")
		}
		if math.IsNaN(*o.Min) || math.IsNaN(*o.Max) || math.IsInf(*o.Min, 0) || math.IsInf(*o.Max, 0) || *o.Min >= *o.Max {
			return invalid(fmt.Sprintf("MULTIVECTOR requires finite MIN < MAX (got %v .. %v)", *o.Min, *o.Max))
		}
		parts = append(parts, "MIN="+formatOptionFloat(*o.Min), "MAX="+formatOptionFloat(*o.Max))
	}

	pqOpts := o.Subspaces != nil || o.Bits != nil || o.CoarseCentroids != nil || o.Norms != nil || o.TrainTokens != nil
	if pqOpts && !storage.isPQ() {
		return invalid("SUBSPACES/BITS/COARSE_CENTROIDS/NORMS/TRAIN_TOKENS are only valid for PQ and IVFPQ")
	}
	if pqOpts {
		if o.Subspaces != nil {
			if *o.Subspaces <= 0 || (o.Dimension > 0 && o.Dimension%*o.Subspaces != 0) {
				return invalid(fmt.Sprintf("invalid SUBSPACES %d for dimension %d", *o.Subspaces, o.Dimension))
			}
			parts = append(parts, "SUBSPACES="+strconv.Itoa(*o.Subspaces))
		}
		if o.Bits != nil {
			if *o.Bits != 4 && *o.Bits != 8 {
				return invalid(fmt.Sprintf("BITS must be 4 or 8, got %d", *o.Bits))
			}
			parts = append(parts, "BITS="+strconv.Itoa(*o.Bits))
		}
		if o.CoarseCentroids != nil {
			if storage != MultiVectorStorageIvfPQ {
				return invalid("COARSE_CENTROIDS is only valid with STORAGE=IVFPQ")
			}
			if *o.CoarseCentroids <= 0 {
				return invalid(fmt.Sprintf("COARSE_CENTROIDS must be > 0, got %d", *o.CoarseCentroids))
			}
			parts = append(parts, "COARSE_CENTROIDS="+strconv.Itoa(*o.CoarseCentroids))
		}
		if o.Norms != nil {
			parts = append(parts, "NORMS="+boolOption(*o.Norms))
		}
		if o.TrainTokens != nil {
			if *o.TrainTokens <= 0 {
				return invalid(fmt.Sprintf("TRAIN_TOKENS must be > 0, got %d", *o.TrainTokens))
			}
			parts = append(parts, "TRAIN_TOKENS="+strconv.Itoa(*o.TrainTokens))
		}
	}
	return strings.Join(parts, ", "), nil
}

func (s MultiVectorStorage) isScalar() bool {
	return s == MultiVectorStorageScalarU8 || s == MultiVectorStorageScalarU16
}

func (s MultiVectorStorage) isPQ() bool {
	return s == MultiVectorStoragePQ || s == MultiVectorStorageIvfPQ
}

func formatOptionFloat(v float64) string {
	return strconv.FormatFloat(v, 'g', -1, 64)
}

func boolOption(v bool) string {
	if v {
		return "TRUE"
	}
	return "FALSE"
}

// PLAIDIndexOptions are the `CREATE INDEX ... USING PLAID WITH (...)` options
// (MULTIVECTOR.md §5.2). Zero values use the engine defaults: nbits=4,
// n_centroids=0 (auto), colbertsar_mode=false.
type PLAIDIndexOptions struct {
	NBits          int // 2 or 4 (default 4)
	NCentroids     int // 0 = auto
	ColBERTSaRMode bool
}

// NewPLAIDIndexInfo builds a PLAID multi-vector index definition.
func NewPLAIDIndexInfo(target string, opts PLAIDIndexOptions) (*IndexInfo, error) {
	nbits := opts.NBits
	if nbits == 0 {
		nbits = 4
	}
	// ColBERTSaR stores no residuals, so nbits is ignored by the engine and
	// the reference's example uses nbits=8; the {2,4} restriction applies to
	// plain PLAID only.
	if !opts.ColBERTSaRMode && nbits != 2 && nbits != 4 {
		return nil, NewInfinityException(int(ErrorCodeInvalidIndexParam),
			fmt.Sprintf("PLAID nbits must be 2 or 4, got %d", nbits))
	}
	if nbits <= 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidIndexParam),
			fmt.Sprintf("PLAID nbits must be > 0, got %d", nbits))
	}
	if opts.NCentroids < 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidIndexParam),
			fmt.Sprintf("PLAID n_centroids must be >= 0, got %d", opts.NCentroids))
	}
	params := map[string]string{
		"nbits":       strconv.Itoa(nbits),
		"n_centroids": strconv.Itoa(opts.NCentroids),
	}
	if opts.ColBERTSaRMode {
		params["colbertsar_mode"] = "true"
	}
	return NewIndexInfo(target, IndexTypePLAID, params), nil
}

// EMVBIndexOptions are the `CREATE INDEX ... USING EMVB WITH (...)` options
// (defaults: pq_subspace_num=1, pq_subspace_bits=8).
type EMVBIndexOptions struct {
	PQSubspaceNum  int // default 1
	PQSubspaceBits int // default 8
}

// NewEMVBIndexInfo builds an EMVB multi-vector index definition.
func NewEMVBIndexInfo(target string, opts EMVBIndexOptions) (*IndexInfo, error) {
	num := opts.PQSubspaceNum
	if num == 0 {
		num = 1
	}
	bits := opts.PQSubspaceBits
	if bits == 0 {
		bits = 8
	}
	if num <= 0 || bits != 4 && bits != 8 {
		return nil, NewInfinityException(int(ErrorCodeInvalidIndexParam),
			fmt.Sprintf("invalid EMVB options pq_subspace_num=%d, pq_subspace_bits=%d", num, bits))
	}
	return NewIndexInfo(target, IndexTypeEMVB, map[string]string{
		"pq_subspace_num":  strconv.Itoa(num),
		"pq_subspace_bits": strconv.Itoa(bits),
	}), nil
}

// SMVEIndexOptions are the `CREATE INDEX ... USING SMVE WITH (...)` options
// (defaults: width=2048, topk=8).
type SMVEIndexOptions struct {
	Width int // default 2048
	TopK  int // default 8
}

// NewSMVEIndexInfo builds an SMVE multi-vector index definition.
func NewSMVEIndexInfo(target string, opts SMVEIndexOptions) (*IndexInfo, error) {
	width := opts.Width
	if width == 0 {
		width = 2048
	}
	topk := opts.TopK
	if topk == 0 {
		topk = 8
	}
	if width <= 0 || topk <= 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidIndexParam),
			fmt.Sprintf("invalid SMVE options width=%d, topk=%d", width, topk))
	}
	return NewIndexInfo(target, IndexTypeSMVE, map[string]string{
		"width": strconv.Itoa(width),
		"topk":  strconv.Itoa(topk),
	}), nil
}

// PLAIDQueryOptions maps the `SEARCH MATCH TENSOR` PLAID options
// (MULTIVECTOR.md §6) into the extraOption map accepted by MatchTensor.
// Zero pointer fields are left unset so the engine keeps its defaults.
type PLAIDQueryOptions struct {
	NIVFProbe              *int     // plaid_n_ivf_probe (default 8, 32 with Gather)
	CentroidScoreThreshold *float64 // plaid_centroid_score_threshold (default -0.1)
	NDocsToScore           *int     // plaid_n_doc_to_score (default topn * 100)
	NFullScores            *int     // plaid_n_full_scores (default topn * 10)
	Gather                 *bool    // plaid_gather (default false)
	GatherPool             *int     // plaid_gather_pool (0 = auto)
	GatherAlpha            *float64 // plaid_gather_alpha (0 = off)
	Filter                 string   // optional WHERE predicate
	EMVBThresholdFirst     *float64
	EMVBThresholdFinal     *float64
}

// ToMap renders the PLAID query options for MatchTensor's extraOption argument.
func (o PLAIDQueryOptions) ToMap() map[string]string {
	m := make(map[string]string)
	if o.NIVFProbe != nil {
		m["plaid_n_ivf_probe"] = strconv.Itoa(*o.NIVFProbe)
	}
	if o.CentroidScoreThreshold != nil {
		m["plaid_centroid_score_threshold"] = formatOptionFloat(*o.CentroidScoreThreshold)
	}
	if o.NDocsToScore != nil {
		m["plaid_n_doc_to_score"] = strconv.Itoa(*o.NDocsToScore)
	}
	if o.NFullScores != nil {
		m["plaid_n_full_scores"] = strconv.Itoa(*o.NFullScores)
	}
	if o.Gather != nil {
		m["plaid_gather"] = boolOption(*o.Gather)
	}
	if o.GatherPool != nil {
		m["plaid_gather_pool"] = strconv.Itoa(*o.GatherPool)
	}
	if o.GatherAlpha != nil {
		m["plaid_gather_alpha"] = formatOptionFloat(*o.GatherAlpha)
	}
	if o.Filter != "" {
		m["filter"] = o.Filter
	}
	if o.EMVBThresholdFirst != nil {
		m["emvb_threshold_first"] = formatOptionFloat(*o.EMVBThresholdFirst)
	}
	if o.EMVBThresholdFinal != nil {
		m["emvb_threshold_final"] = formatOptionFloat(*o.EMVBThresholdFinal)
	}
	return m
}

// MatchTensorFusionParams builds the `fusionParams` map for
// `Fusion("match_tensor", topn, ...)` in reranker-only mode
// (MULTIVECTOR.md §7). QueryTensor accepts `[][]float64`, `[][]float32`
// (multi-vector MaxSim) or a `VEC` (legacy 1-D tensor).
//
// BudgetRerank, Alpha, Beta and KCandidates control the budgeted rerank path:
// alpha prunes by relative coarse score, beta stops after that many
// consecutive non-improving candidates, and k_candidates caps the coarse pool.
type MatchTensorFusionParams struct {
	ColumnName   string
	QueryTensor  interface{}
	ElementType  string // default "float"
	MatchMethod  string // default "MaxSim"
	BudgetRerank *bool  // default false
	Alpha        *float64
	Beta         *int
	KCandidates  *int
	OptionsText  string // raw extra options, appended verbatim
}

// ToMap renders MatchTensorFusionParams for QueryBuilder.Fusion / Table.Fusion.
func (p MatchTensorFusionParams) ToMap() map[string]interface{} {
	m := make(map[string]interface{})
	if p.ColumnName != "" {
		m["column_name"] = p.ColumnName
	}
	if p.QueryTensor != nil {
		m["query_tensor"] = p.QueryTensor
	}
	if p.ElementType != "" {
		m["element_type"] = p.ElementType
	}
	if p.MatchMethod != "" {
		m["match_method"] = p.MatchMethod
	}
	if p.BudgetRerank != nil {
		m["budget_rerank"] = boolOption(*p.BudgetRerank)
	}
	if p.Alpha != nil {
		m["alpha"] = formatOptionFloat(*p.Alpha)
	}
	if p.Beta != nil {
		m["beta"] = strconv.Itoa(*p.Beta)
	}
	if p.KCandidates != nil {
		m["k_candidates"] = strconv.Itoa(*p.KCandidates)
	}
	if p.OptionsText != "" {
		m["options_text"] = p.OptionsText
	}
	return m
}
