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
	"sort"
	"strconv"
	"strings"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// QueryBuilder provides a fluent interface for building queries
type QueryBuilder struct {
	columns        []*thriftapi.ParsedExpr
	highlight      []*thriftapi.ParsedExpr
	search         *thriftapi.SearchExpr
	filter         *thriftapi.ParsedExpr
	groupby        []*thriftapi.ParsedExpr
	having         *thriftapi.ParsedExpr
	limit          *thriftapi.ParsedExpr
	offset         *thriftapi.ParsedExpr
	sort           []*thriftapi.OrderByExpr
	totalHitsCount bool
}

// NewQueryBuilder creates a new QueryBuilder instance
func NewQueryBuilder() *QueryBuilder {
	return &QueryBuilder{}
}

var knnDistanceTypeMap = map[string]thriftapi.KnnDistanceType{
	"l2":      thriftapi.KnnDistanceType_L2,
	"cosine":  thriftapi.KnnDistanceType_Cosine,
	"cos":     thriftapi.KnnDistanceType_Cosine,
	"ip":      thriftapi.KnnDistanceType_InnerProduct,
	"hamming": thriftapi.KnnDistanceType_Hamming,
}

func parseKnnDistanceType(distanceType string) (thriftapi.KnnDistanceType, error) {
	distType, ok := knnDistanceTypeMap[strings.ToLower(distanceType)]
	if !ok {
		return 0, NewInfinityException(int(ErrorCodeInvalidKNNDistanceType), fmt.Sprintf("Invalid distance type: %s", distanceType))
	}
	return distType, nil
}

func parseKnnOptParams(knnParams map[string]string) ([]*thriftapi.InitParameter, *thriftapi.ParsedExpr, error) {
	var knnOptParams []*thriftapi.InitParameter
	if knnParams == nil {
		return nil, nil, nil
	}
	optionalFilter, err := getSearchOptionalFilterFromOptParams(knnParams)
	if err != nil {
		return nil, nil, err
	}
	for k, v := range knnParams {
		if strings.ToLower(k) == "filter" {
			continue
		}
		param := thriftapi.NewInitParameter()
		param.ParamName = strings.ToLower(k)
		param.ParamValue = strings.ToLower(v)
		knnOptParams = append(knnOptParams, param)
	}
	return knnOptParams, optionalFilter, nil
}

func parseIntParsedExpr(value int) *thriftapi.ParsedExpr {
	literal := int64(value)
	return &thriftapi.ParsedExpr{
		Type: &thriftapi.ParsedExprType{
			ConstantExpr: &thriftapi.ConstantExpr{
				LiteralType: thriftapi.LiteralType_Int64,
				I64Value:    &literal,
			},
		},
	}
}

func int16Values(dataSlice []float64) []int16 {
	out := make([]int16, len(dataSlice))
	for i, v := range dataSlice {
		out[i] = int16(v)
	}
	return out
}

func parseDenseVectorData(embeddingData interface{}) ([]float64, error) {
	switch v := embeddingData.(type) {
	case []float64:
		return v, nil
	case []float32:
		dataSlice := make([]float64, len(v))
		for i, val := range v {
			dataSlice[i] = float64(val)
		}
		return dataSlice, nil
	case Float64Vector:
		return []float64(v), nil
	case Float32Vector:
		dataSlice := make([]float64, len(v))
		for i, val := range v {
			dataSlice[i] = float64(val)
		}
		return dataSlice, nil
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidDataType), fmt.Sprintf("Invalid embedding data, type should be vector, but got %T", embeddingData))
	}
}

func packBitEmbedding(dataSlice []float64) ([]float64, error) {
	if len(dataSlice)%8 != 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidEmbeddingDataType), "Embeddings with data bit must have dimension of times of 8!")
	}
	dimensions := len(dataSlice) / 8
	newData := make([]float64, dimensions)
	for i := 0; i < dimensions; i++ {
		bitunit := 0
		for bitIdx := 0; bitIdx < 8; bitIdx++ {
			if dataSlice[i*8+bitIdx] > 0 {
				bitunit |= (1 << bitIdx)
			}
		}
		newData[i] = float64(bitunit)
	}
	return newData, nil
}

func buildEmbeddingData(dataSlice []float64, embeddingDataType string) (*thriftapi.EmbeddingData, thriftapi.ElementType, error) {
	data := thriftapi.NewEmbeddingData()
	switch strings.ToLower(embeddingDataType) {
	case "bit":
		data.U8ArrayValue = int16Values(dataSlice)
		return data, thriftapi.ElementType_ElementBit, nil
	case "uint8":
		data.U8ArrayValue = int16Values(dataSlice)
		return data, thriftapi.ElementType_ElementUInt8, nil
	case "int8":
		data.I8ArrayValue = int16Values(dataSlice)
		return data, thriftapi.ElementType_ElementInt8, nil
	case "int16":
		data.I16ArrayValue = int16Values(dataSlice)
		return data, thriftapi.ElementType_ElementInt16, nil
	case "int", "int32":
		arr := make([]int32, len(dataSlice))
		for i, v := range dataSlice {
			arr[i] = int32(v)
		}
		data.I32ArrayValue = arr
		return data, thriftapi.ElementType_ElementInt32, nil
	case "int64":
		arr := make([]int64, len(dataSlice))
		for i, v := range dataSlice {
			arr[i] = int64(v)
		}
		data.I64ArrayValue = arr
		return data, thriftapi.ElementType_ElementInt64, nil
	case "float", "float32":
		data.F32ArrayValue = dataSlice
		return data, thriftapi.ElementType_ElementFloat32, nil
	case "double", "float64":
		data.F64ArrayValue = dataSlice
		return data, thriftapi.ElementType_ElementFloat64, nil
	case "float16":
		data.F16ArrayValue = dataSlice
		return data, thriftapi.ElementType_ElementFloat16, nil
	case "bfloat16":
		data.Bf16ArrayValue = dataSlice
		return data, thriftapi.ElementType_ElementBFloat16, nil
	default:
		return nil, 0, NewInfinityException(int(ErrorCodeInvalidEmbeddingDataType), fmt.Sprintf("Invalid embedding data type: %s", embeddingDataType))
	}
}

// Reset resets all query builder fields to their initial state
func (qb *QueryBuilder) Reset() *QueryBuilder {
	qb.columns = nil
	qb.highlight = nil
	qb.search = nil
	qb.filter = nil
	qb.groupby = nil
	qb.having = nil
	qb.limit = nil
	qb.offset = nil
	qb.sort = nil
	qb.totalHitsCount = false
	return qb
}

// MatchDense performs dense vector search
func (qb *QueryBuilder) MatchDense(
	vectorColumnName string,
	embeddingData interface{},
	embeddingDataType string,
	distanceType string,
	topn int,
	knnParams map[string]string,
) (*QueryBuilder, error) {
	if qb.search == nil {
		qb.search = thriftapi.NewSearchExpr()
	}

	if !isValidTopN(topn) {
		return nil, NewInfinityException(int(ErrorCodeInvalidTopKType), fmt.Sprintf("Invalid topn, type should be int, but got %T", topn))
	}

	// Check if this is an FDE object
	if fde, ok := embeddingData.(FDE); ok {
		return qb.handleFDEMatchDense(vectorColumnName, fde, embeddingDataType, distanceType, topn, knnParams)
	}

	dataSlice, err := parseDenseVectorData(embeddingData)
	if err != nil {
		return nil, err
	}
	if strings.ToLower(embeddingDataType) == "bit" {
		dataSlice, err = packBitEmbedding(dataSlice)
		if err != nil {
			return nil, err
		}
	}
	data, elemType, err := buildEmbeddingData(dataSlice, embeddingDataType)
	if err != nil {
		return nil, err
	}
	distType, err := parseKnnDistanceType(distanceType)
	if err != nil {
		return nil, err
	}
	knnOptParams, optionalFilter, err := parseKnnOptParams(knnParams)
	if err != nil {
		return nil, err
	}

	// Create KnnExpr
	columnExpr := thriftapi.NewColumnExpr()
	columnExpr.ColumnName = []string{vectorColumnName}
	columnExpr.Star = false

	knnExpr := thriftapi.NewKnnExpr()
	knnExpr.ColumnExpr = columnExpr
	knnExpr.EmbeddingData = data
	knnExpr.EmbeddingDataType = elemType
	knnExpr.DistanceType = distType
	knnExpr.Topn = int64(topn)
	knnExpr.OptParams = knnOptParams
	knnExpr.FilterExpr = optionalFilter

	genericMatchExpr := thriftapi.NewGenericMatchExpr()
	genericMatchExpr.MatchVectorExpr = knnExpr

	qb.search.MatchExprs = append(qb.search.MatchExprs, genericMatchExpr)
	return qb, nil
}

// handleFDEMatchDense handles FDE function call in match_dense
func (qb *QueryBuilder) handleFDEMatchDense(
	vectorColumnName string,
	fdeData FDE,
	embeddingDataType string,
	distanceType string,
	topn int,
	knnParams map[string]string,
) (*QueryBuilder, error) {
	// Create FDE function expression
	fdeFunction := thriftapi.NewFunctionExpr()
	fdeFunction.FunctionName = "FDE"

	// Create tensor data constant expression
	tensorConstant := thriftapi.NewConstantExpr()
	tensorConstant.LiteralType = thriftapi.LiteralType_DoubleTensor
	tensorConstant.F64TensorValue = fdeData.TensorData

	// Create target dimension constant expression
	targetDimConstant := thriftapi.NewConstantExpr()
	targetDimConstant.LiteralType = thriftapi.LiteralType_Int64
	targetDimConstant.I64Value = &[]int64{int64(fdeData.TargetDimension)}[0]

	// Create parsed expressions for arguments
	tensorParsedExpr := &thriftapi.ParsedExpr{
		Type: &thriftapi.ParsedExprType{
			ConstantExpr: tensorConstant,
		},
	}

	targetDimParsedExpr := &thriftapi.ParsedExpr{
		Type: &thriftapi.ParsedExprType{
			ConstantExpr: targetDimConstant,
		},
	}

	fdeFunction.Arguments = []*thriftapi.ParsedExpr{tensorParsedExpr, targetDimParsedExpr}

	distType, err := parseKnnDistanceType(distanceType)
	if err != nil {
		return nil, err
	}

	fdeElementTypes := map[string]thriftapi.ElementType{
		"float":    thriftapi.ElementType_ElementFloat32,
		"float32":  thriftapi.ElementType_ElementFloat32,
		"double":   thriftapi.ElementType_ElementFloat64,
		"float64":  thriftapi.ElementType_ElementFloat64,
		"float16":  thriftapi.ElementType_ElementFloat16,
		"bfloat16": thriftapi.ElementType_ElementBFloat16,
	}
	elemType, ok := fdeElementTypes[strings.ToLower(embeddingDataType)]
	if !ok {
		return nil, NewInfinityException(int(ErrorCodeInvalidEmbeddingDataType), fmt.Sprintf("Invalid embedding data type: %s", embeddingDataType))
	}
	knnOptParams, optionalFilter, err := parseKnnOptParams(knnParams)
	if err != nil {
		return nil, err
	}

	// Create KnnExpr with FDE function as query_embedding_expr
	columnExpr := thriftapi.NewColumnExpr()
	columnExpr.ColumnName = []string{vectorColumnName}
	columnExpr.Star = false

	knnExpr := thriftapi.NewKnnExpr()
	knnExpr.ColumnExpr = columnExpr
	knnExpr.EmbeddingDataType = elemType
	knnExpr.DistanceType = distType
	knnExpr.Topn = int64(topn)
	knnExpr.OptParams = knnOptParams
	knnExpr.FilterExpr = optionalFilter
	knnExpr.QueryEmbeddingExpr = fdeFunction

	genericMatchExpr := thriftapi.NewGenericMatchExpr()
	genericMatchExpr.MatchVectorExpr = knnExpr

	qb.search.MatchExprs = append(qb.search.MatchExprs, genericMatchExpr)
	return qb, nil
}

// MatchSparse performs sparse vector search
func (qb *QueryBuilder) MatchSparse(
	vectorColumnName string,
	sparseData *SparseVector,
	metricType string,
	topn int,
	optParams map[string]string,
) (*QueryBuilder, error) {
	if qb.search == nil {
		qb.search = thriftapi.NewSearchExpr()
	}

	optionalFilter, err := getSearchOptionalFilterFromOptParams(optParams)
	if err != nil {
		return nil, err
	}
	matchSparseExpr := makeMatchSparseExpr(vectorColumnName, sparseData, metricType, topn, optParams, optionalFilter)

	genericMatchExpr := thriftapi.NewGenericMatchExpr()
	genericMatchExpr.MatchSparseExpr = matchSparseExpr

	qb.search.MatchExprs = append(qb.search.MatchExprs, genericMatchExpr)
	return qb, nil
}

// MatchText performs full-text search
func (qb *QueryBuilder) MatchText(
	fields string,
	matchingText string,
	topn int,
	extraOptions map[string]string,
) (*QueryBuilder, error) {
	if qb.search == nil {
		qb.search = thriftapi.NewSearchExpr()
	}

	matchExpr := thriftapi.NewMatchExpr()
	matchExpr.Fields = fields
	matchExpr.MatchingText = matchingText

	optionsText := fmt.Sprintf("topn=%d", topn)
	if extraOptions != nil {
		filterExpr, err := getSearchOptionalFilterFromOptParams(extraOptions)
		if err != nil {
			return nil, err
		}
		matchExpr.FilterExpr = filterExpr
		for k, v := range extraOptions {
			if strings.ToLower(k) == "filter" {
				continue
			}
			optionsText += fmt.Sprintf(";%s=%s", k, v)
		}
	}
	matchExpr.OptionsText = optionsText

	genericMatchExpr := thriftapi.NewGenericMatchExpr()
	genericMatchExpr.MatchTextExpr = matchExpr

	qb.search.MatchExprs = append(qb.search.MatchExprs, genericMatchExpr)
	return qb, nil
}

// MatchTensor performs tensor / multi-vector search (MULTIVECTOR.md §6).
// queryData accepts 1-D and 2-D float slices, VEC, or 3-D token tensors.
// extraOption carries the semicolon-separated MATCH TENSOR options (topn,
// threshold, filter, emvb_threshold_*, plaid_*); keys are rendered in sorted
// order and a valid `topn` from extraOption is ignored in favour of the topn
// argument (an invalid one is rejected).
// The `filter` predicate is kept in the option string because the server's
// Thrift tensor-match reader takes filters from `extra_options`, not from
// `filter_expr`.
func (qb *QueryBuilder) MatchTensor(
	columnName string,
	queryData interface{},
	queryDataType string,
	topn int,
	extraOption map[string]string,
) (*QueryBuilder, error) {
	if qb.search == nil {
		qb.search = thriftapi.NewSearchExpr()
	}
	if !isValidTopN(topn) {
		return nil, NewInfinityException(int(ErrorCodeInvalidTopKType), fmt.Sprintf("Invalid topn: %d", topn))
	}

	validTypes := map[string]bool{
		"bit": true, "uint8": true, "int8": true, "int16": true,
		"int": true, "int32": true, "int64": true,
		"float": true, "float32": true, "double": true, "float64": true,
		"float16": true, "bfloat16": true,
	}
	if !validTypes[strings.ToLower(queryDataType)] {
		return nil, NewInfinityException(int(ErrorCodeInvalidEmbeddingDataType),
			fmt.Sprintf("Invalid embedding data type: %s", queryDataType))
	}
	tensorData := convertTensorData(queryData)
	if len(tensorData) == 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "MatchTensor queryData must not be empty")
	}
	for i, row := range tensorData {
		if len(row) == 0 {
			return nil, NewInfinityException(int(ErrorCodeInvalidExpression),
				fmt.Sprintf("MatchTensor queryData row %d must not be empty", i))
		}
	}

	optionStr := fmt.Sprintf("topn=%d", topn)
	var optionalFilter *thriftapi.ParsedExpr
	if len(extraOption) > 0 {
		keys := make([]string, 0, len(extraOption))
		for k := range extraOption {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		for _, k := range keys {
			v := extraOption[k]
			if strings.EqualFold(k, "topn") {
				// The positional topn wins, but an invalid extra option must
				// still be rejected rather than silently ignored.
				n, err := strconv.ParseInt(strings.TrimSpace(v), 10, 64)
				if err != nil || n <= 0 || n > int64(math.MaxUint32/100) {
					return nil, NewInfinityException(int(ErrorCodeInvalidTopKType),
						fmt.Sprintf("invalid MatchTensor option topn=%q", v))
				}
				continue
			}
			if k == "" || strings.ContainsAny(k, ";='") {
				return nil, NewInfinityException(int(ErrorCodeInvalidExpression),
					fmt.Sprintf("invalid MatchTensor option key %q", k))
			}
			switch strings.ToLower(k) {
			case "filter":
				parsed, err := ParseFilter(v)
				if err != nil {
					return nil, err
				}
				optionalFilter = parsed
				// The server reads filter from the option string; dropping it
				// here would silently widen the query to all rows.
				optionStr += ";filter=" + v
			default:
				if strings.ContainsAny(v, ";") {
					return nil, NewInfinityException(int(ErrorCodeInvalidExpression),
						fmt.Sprintf("invalid MatchTensor option value for %q", k))
				}
				optionStr += ";" + k + "=" + v
			}
		}
	}

	matchTensorExpr := makeMatchTensorExpr(columnName, queryData, queryDataType, "maxsim", optionStr, optionalFilter)

	genericMatchExpr := thriftapi.NewGenericMatchExpr()
	genericMatchExpr.MatchTensorExpr = matchTensorExpr

	qb.search.MatchExprs = append(qb.search.MatchExprs, genericMatchExpr)
	return qb, nil
}

// Fusion combines multiple search results
func (qb *QueryBuilder) Fusion(
	method string,
	topn int,
	fusionParams map[string]interface{},
) (*QueryBuilder, error) {
	if qb.search == nil {
		qb.search = thriftapi.NewSearchExpr()
	}

	fusionExpr := thriftapi.NewFusionExpr()
	fusionExpr.Method = method

	finalOptionText := fmt.Sprintf("topn=%d", topn)
	methodLower := strings.ToLower(method)

	switch methodLower {
	case "rrf", "weighted_sum":
		if fusionParams != nil {
			for k, v := range fusionParams {
				if strings.ToLower(k) == "topn" {
					return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "topn is not allowed in fusion params")
				}
				finalOptionText += fmt.Sprintf(";%s=%v", k, v)
			}
		}
	case "match_tensor":
		if fusionParams == nil {
			return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "fusion_params is required for match_tensor fusion")
		}
		if queryTensor, ok := fusionParams["query_tensor"].(VEC); ok {
			// Legacy VEC path: encoded in OptionalMatchTensorExpr, while the
			// budget rerank options still travel in OptionsText.
			field, _ := fusionParams["field"].(string)
			if field == "" {
				field, _ = fusionParams["column_name"].(string)
			}
			elementType, _ := fusionParams["element_type"].(string)
			optionsText, err := buildMatchTensorFusionExtras(topn, fusionParams)
			if err != nil {
				return nil, err
			}
			fusionExpr.OptionalMatchTensorExpr = makeMatchTensorExpr(field, queryTensor, elementType, "maxsim", "", nil)
			finalOptionText = optionsText
		} else if qt, exists := fusionParams["query_tensor"]; exists && qt != nil {
			optionsText, err := buildMatchTensorFusionOptions(topn, fusionParams)
			if err != nil {
				return nil, err
			}
			finalOptionText = optionsText
		} else if extraOptions, ok := fusionParams["options_text"].(string); ok && extraOptions != "" {
			if strings.Contains(extraOptions, "'") {
				return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "fusion_params.options_text must not contain single quotes")
			}
			finalOptionText = fmt.Sprintf("%s;topn=%d", extraOptions, topn)
		} else {
			return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "match_tensor fusion requires query_tensor or options_text")
		}
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "Invalid fusion method")
	}

	fusionExpr.OptionsText = finalOptionText
	qb.search.FusionExprs = append(qb.search.FusionExprs, fusionExpr)
	return qb, nil
}

// buildMatchTensorFusionOptions renders the semicolon-separated fusion options
// consumed by the server's match_tensor fusion parser when a 2-D query tensor
// is passed as options text rather than OptionalMatchTensorExpr.
func buildMatchTensorFusionOptions(topn int, fusionParams map[string]interface{}) (string, error) {
	invalid := func(msg string) error {
		return NewInfinityException(int(ErrorCodeInvalidExpression), msg)
	}
	hasBadChar := func(s string) bool {
		return strings.Contains(s, "'") || strings.Contains(s, ";")
	}

	field, _ := fusionParams["field"].(string)
	if field == "" {
		field, _ = fusionParams["column_name"].(string)
	}
	if field == "" {
		return "", invalid("match_tensor fusion requires field (or column_name)")
	}
	if hasBadChar(field) {
		return "", invalid("match_tensor fusion field must not contain ' or ;")
	}

	var rows [][]float64
	switch qt := fusionParams["query_tensor"].(type) {
	case [][]float64:
		rows = qt
	case [][]float32:
		rows = make([][]float64, len(qt))
		for i, row := range qt {
			rows[i] = make([]float64, len(row))
			for j, v := range row {
				rows[i][j] = float64(v)
			}
		}
	default:
		return "", invalid(fmt.Sprintf("fusion_params.query_tensor must be VEC, [][]float64 or [][]float32, got %T", fusionParams["query_tensor"]))
	}
	if len(rows) == 0 {
		return "", invalid("fusion_params.query_tensor must not be empty")
	}
	var sb strings.Builder
	sb.WriteString("[[")
	for i, row := range rows {
		if len(row) == 0 {
			return "", invalid("fusion_params.query_tensor rows must not be empty")
		}
		if i > 0 {
			sb.WriteString("],[")
		}
		for j, v := range row {
			if j > 0 {
				sb.WriteByte(',')
			}
			sb.WriteString(strconv.FormatFloat(v, 'g', -1, 64))
		}
	}
	sb.WriteString("]]")

	elementType, _ := fusionParams["element_type"].(string)
	if elementType == "" {
		elementType = "float"
	}
	if hasBadChar(elementType) {
		return "", invalid("match_tensor fusion element_type must not contain ' or ;")
	}
	matchMethod, _ := fusionParams["match_method"].(string)
	if matchMethod == "" {
		matchMethod = "MaxSim"
	}
	if hasBadChar(matchMethod) {
		return "", invalid("match_tensor fusion match_method must not contain ' or ;")
	}

	parts := []string{
		"column_name=" + field,
		"search_tensor=" + sb.String(),
		"tensor_data_type=" + elementType,
		"match_method=" + matchMethod,
	}

	extras, err := buildMatchTensorFusionExtras(topn, fusionParams)
	if err != nil {
		return "", err
	}
	parts = append(parts, extras)
	return strings.Join(parts, ";"), nil
}

// buildMatchTensorFusionExtras renders the budget-rerank options and any extra
// parameters for `FUSION('match_tensor', ...)`, shared by the 2-D query-tensor
// path and the legacy VEC path.
func buildMatchTensorFusionExtras(topn int, fusionParams map[string]interface{}) (string, error) {
	invalid := func(msg string) error {
		return NewInfinityException(int(ErrorCodeInvalidExpression), msg)
	}
	hasBadChar := func(s string) bool {
		return strings.Contains(s, "'") || strings.Contains(s, ";")
	}
	if err := validateBudgetRerankParams(fusionParams); err != nil {
		return "", err
	}

	reserved := map[string]bool{
		"query_tensor": true,
		"field":        true,
		"column_name":  true,
		"element_type": true,
		"match_method": true,
		"options_text": true,
	}
	parts := make([]string, 0, len(fusionParams)+1)
	extraKeys := make([]string, 0, len(fusionParams))
	for k := range fusionParams {
		if strings.EqualFold(k, "topn") || reserved[k] {
			continue
		}
		extraKeys = append(extraKeys, k)
	}
	sort.Strings(extraKeys)
	for _, k := range extraKeys {
		val := fmt.Sprint(fusionParams[k])
		if k == "" || hasBadChar(k) || hasBadChar(val) {
			return "", invalid(fmt.Sprintf("invalid match_tensor fusion param %q=%q: keys and values must not be empty or contain ' or ;", k, val))
		}
		parts = append(parts, k+"="+val)
	}

	if extraOptions, ok := fusionParams["options_text"].(string); ok && extraOptions != "" {
		if strings.Contains(extraOptions, "'") {
			return "", invalid("fusion_params.options_text must not contain single quotes")
		}
		parts = append(parts, extraOptions)
	}
	parts = append(parts, fmt.Sprintf("topn=%d", topn))
	return strings.Join(parts, ";"), nil
}

// validateBudgetRerankParams rejects malformed budget rerank parameters before
// they reach the server, where non-numeric values silently fall back to engine
// defaults (a different answer than the caller requested).
func validateBudgetRerankParams(fusionParams map[string]interface{}) error {
	invalid := func(key string, val interface{}) error {
		return NewInfinityException(int(ErrorCodeInvalidExpression),
			fmt.Sprintf("invalid match_tensor fusion %s: %v", key, val))
	}
	for k, v := range fusionParams {
		switch strings.ToLower(k) {
		case "budget_rerank":
			switch val := v.(type) {
			case bool:
				// ok
			case string:
				switch strings.ToLower(strings.TrimSpace(val)) {
				case "true", "false", "1", "0":
				default:
					return invalid(k, v)
				}
			default:
				return invalid(k, v)
			}
		case "alpha":
			s := strings.TrimSpace(fmt.Sprint(v))
			f, err := strconv.ParseFloat(s, 64)
			if err != nil || math.IsNaN(f) || math.IsInf(f, 0) {
				return invalid(k, v)
			}
		case "beta", "k_candidates":
			s := strings.TrimSpace(fmt.Sprint(v))
			n, err := strconv.Atoi(s)
			if err != nil || n < 0 {
				return invalid(k, v)
			}
		}
	}
	return nil
}

func (qb *QueryBuilder) applyFilter(target **thriftapi.ParsedExpr, expr string) (*QueryBuilder, error) {
	parsed, err := ParseFilter(expr)
	if err != nil {
		return nil, err
	}
	*target = parsed
	return qb, nil
}

// Filter applies a filter condition
func (qb *QueryBuilder) Filter(where string) (*QueryBuilder, error) {
	return qb.applyFilter(&qb.filter, where)
}

// Limit sets the limit
func (qb *QueryBuilder) Limit(limit int) *QueryBuilder {
	qb.limit = parseIntParsedExpr(limit)
	return qb
}

// Offset sets the offset
func (qb *QueryBuilder) Offset(offset int) *QueryBuilder {
	qb.offset = parseIntParsedExpr(offset)
	return qb
}

// GroupBy sets group by columns
func (qb *QueryBuilder) GroupBy(columns interface{}) (*QueryBuilder, error) {
	var columnNames []string
	switch v := columns.(type) {
	case string:
		columnNames = []string{strings.ToLower(v)}
	case []string:
		columnNames = make([]string, len(v))
		for i, col := range v {
			columnNames[i] = strings.ToLower(col)
		}
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidParameterValue), "columns must be a string or []string")
	}

	groupByList := make([]*thriftapi.ParsedExpr, 0, len(columnNames))
	for _, column := range columnNames {
		parsedExpr, err := ParseExpr(column)
		if err != nil {
			return nil, err
		}
		groupByList = append(groupByList, parsedExpr)
	}
	qb.groupby = groupByList
	return qb, nil
}

// Having applies having clause
func (qb *QueryBuilder) Having(having string) (*QueryBuilder, error) {
	return qb.applyFilter(&qb.having, having)
}

// Output specifies output columns
func (qb *QueryBuilder) Output(columns []string) (*QueryBuilder, error) {
	selectList := make([]*thriftapi.ParsedExpr, 0, len(columns))

	for _, column := range columns {
		columnLower := strings.ToLower(column)

		switch columnLower {
		case "*":
			columnExpr := &thriftapi.ColumnExpr{
				Star:       true,
				ColumnName: []string{},
			}
			exprType := &thriftapi.ParsedExprType{
				ColumnExpr: columnExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_row_id":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "row_id",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_create_timestamp":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "create_timestamp",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_delete_timestamp":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "delete_timestamp",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_score":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "score",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_similarity":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "similarity",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_distance":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "distance",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_score_factors":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "score_factors",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_similarity_factors":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "similarity_factors",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		case "_distance_factors":
			funcExpr := &thriftapi.FunctionExpr{
				FunctionName: "distance_factors",
				Arguments:    []*thriftapi.ParsedExpr{},
			}
			exprType := &thriftapi.ParsedExprType{
				FunctionExpr: funcExpr,
			}
			parsedExpr := &thriftapi.ParsedExpr{
				Type: exprType,
			}
			selectList = append(selectList, parsedExpr)
		default:
			parsedExpr, err := ParseExpr(column)
			if err != nil {
				return nil, err
			}
			selectList = append(selectList, parsedExpr)
		}
	}

	qb.columns = selectList
	return qb, nil
}

// Highlight specifies highlight columns
func (qb *QueryBuilder) Highlight(columns []string) (*QueryBuilder, error) {
	highlightList := make([]*thriftapi.ParsedExpr, 0, len(columns))
	for _, column := range columns {
		columnLower := strings.ToLower(column)
		parsedExpr, err := ParseExpr(columnLower)
		if err != nil {
			return nil, err
		}
		highlightList = append(highlightList, parsedExpr)
	}
	qb.highlight = highlightList
	return qb, nil
}

// Option sets options
func (qb *QueryBuilder) Option(optionKV map[string]interface{}) *QueryBuilder {
	if val, ok := optionKV["total_hits_count"]; ok {
		if boolVal, ok := val.(bool); ok {
			qb.totalHitsCount = boolVal
		}
	}
	return qb
}

func parseSortExpr(expr string) (*thriftapi.ParsedExpr, error) {
	switch expr {
	case "*":
		return &thriftapi.ParsedExpr{
			Type: &thriftapi.ParsedExprType{
				ColumnExpr: &thriftapi.ColumnExpr{
					Star:       true,
					ColumnName: []string{},
				},
			},
		}, nil
	case "_row_id", "_create_timestamp", "_delete_timestamp", "_score", "_similarity",
		"_distance", "_score_factors", "_similarity_factors", "_distance_factors":
		return &thriftapi.ParsedExpr{
			Type: &thriftapi.ParsedExprType{
				FunctionExpr: &thriftapi.FunctionExpr{
					FunctionName: strings.TrimPrefix(expr, "_"),
					Arguments:    []*thriftapi.ParsedExpr{},
				},
			},
		}, nil
	default:
		return ParseExpr(expr)
	}
}

// Sort sets sort order
func (qb *QueryBuilder) Sort(orderByExprList [][2]interface{}) (*QueryBuilder, error) {
	sortList := make([]*thriftapi.OrderByExpr, 0, len(orderByExprList))

	for _, orderByExpr := range orderByExprList {
		if len(orderByExpr) != 2 {
			return nil, NewInfinityException(int(ErrorCodeInvalidParameterValue), "order by expression must have 2 elements")
		}

		orderByExprStr, ok := orderByExpr[0].(string)
		if !ok {
			return nil, NewInfinityException(int(ErrorCodeInvalidParameterValue), "order by column must be a string")
		}
		orderByExprStr = strings.ToLower(orderByExprStr)

		sortType, ok := orderByExpr[1].(SortType)
		if !ok {
			return nil, NewInfinityException(int(ErrorCodeInvalidParameterValue), "order by sort type must be SortType")
		}

		parsedExpr, err := parseSortExpr(orderByExprStr)
		if err != nil {
			return nil, err
		}

		orderByExprObj := &thriftapi.OrderByExpr{
			Expr: parsedExpr,
			Asc:  sortType == SortTypeAsc,
		}
		sortList = append(sortList, orderByExprObj)
	}

	qb.sort = sortList
	return qb, nil
}

// GetColumns returns the output columns
func (qb *QueryBuilder) GetColumns() []*thriftapi.ParsedExpr {
	return qb.columns
}

// GetHighlight returns the highlight expressions
func (qb *QueryBuilder) GetHighlight() []*thriftapi.ParsedExpr {
	return qb.highlight
}

// GetSearch returns the search expression
func (qb *QueryBuilder) GetSearch() *thriftapi.SearchExpr {
	return qb.search
}

// GetFilter returns the filter expression
func (qb *QueryBuilder) GetFilter() *thriftapi.ParsedExpr {
	return qb.filter
}

// GetGroupBy returns the group by expressions
func (qb *QueryBuilder) GetGroupBy() []*thriftapi.ParsedExpr {
	return qb.groupby
}

// GetHaving returns the having expression
func (qb *QueryBuilder) GetHaving() *thriftapi.ParsedExpr {
	return qb.having
}

// GetLimit returns the limit expression
func (qb *QueryBuilder) GetLimit() *thriftapi.ParsedExpr {
	return qb.limit
}

// GetOffset returns the offset expression
func (qb *QueryBuilder) GetOffset() *thriftapi.ParsedExpr {
	return qb.offset
}

// GetSort returns the sort expressions
func (qb *QueryBuilder) GetSort() []*thriftapi.OrderByExpr {
	return qb.sort
}

// GetTotalHitsCount returns the total hits count flag
func (qb *QueryBuilder) GetTotalHitsCount() bool {
	return qb.totalHitsCount
}

// isValidTopN checks if topn is a valid integer
func isValidTopN(topn int) bool {
	return topn > 0
}

// getSearchOptionalFilterFromOptParams extracts filter from opt params.
//
// The key is matched case-insensitively: the option loop that forwards the
// remaining parameters skips `Filter` regardless of case, so a lookup that
// only knew `"filter"` left a `{"Filter": "id > 1"}` call unfiltered *and*
// silently dropped the option — a wider answer than the caller asked for.
func getSearchOptionalFilterFromOptParams(optParams map[string]string) (*thriftapi.ParsedExpr, error) {
	for key, filterStr := range optParams {
		if !strings.EqualFold(key, "filter") {
			continue
		}
		filterExpr, err := ParseFilter(filterStr)
		if err != nil {
			// A filter the client sent and the SDK could not parse must fail
			// the call. Dropping it ran the query **unfiltered** and reported
			// success — a wider result than the one asked for.
			return nil, err
		}
		return filterExpr, nil
	}
	return nil, nil
}

// makeMatchSparseExpr creates a MatchSparseExpr
func makeMatchSparseExpr(
	vectorColumnName string,
	sparseData *SparseVector,
	metricType string,
	topn int,
	optParams map[string]string,
	optionalFilter *thriftapi.ParsedExpr,
) *thriftapi.MatchSparseExpr {
	columnExpr := thriftapi.NewColumnExpr()
	columnExpr.ColumnName = []string{vectorColumnName}
	columnExpr.Star = false

	// Create sparse data constant expression
	querySparseExpr := thriftapi.NewConstantExpr()
	querySparseExpr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
	querySparseExpr.I64ArrayIdx = make([]int64, len(sparseData.Indices))
	for i, idx := range sparseData.Indices {
		querySparseExpr.I64ArrayIdx[i] = int64(idx)
	}
	querySparseExpr.F64ArrayValue = sparseData.Values

	// Handle optional parameters
	var sparseOptParams []*thriftapi.InitParameter
	for k, v := range optParams {
		if strings.ToLower(k) == "filter" {
			continue
		}
		param := thriftapi.NewInitParameter()
		param.ParamName = strings.ToLower(k)
		param.ParamValue = v
		sparseOptParams = append(sparseOptParams, param)
	}

	matchSparseExpr := thriftapi.NewMatchSparseExpr()
	matchSparseExpr.ColumnExpr = columnExpr
	matchSparseExpr.QuerySparseExpr = querySparseExpr
	matchSparseExpr.MetricType = metricType
	matchSparseExpr.Topn = int64(topn)
	matchSparseExpr.OptParams = sparseOptParams
	matchSparseExpr.FilterExpr = optionalFilter

	return matchSparseExpr
}

// makeMatchTensorExpr creates a MatchTensorExpr
func makeMatchTensorExpr(
	vectorColumnName string,
	embeddingData interface{},
	embeddingDataType string,
	methodType string,
	extraOption string,
	filterExpr *thriftapi.ParsedExpr,
) *thriftapi.MatchTensorExpr {
	tensorData := convertTensorData(embeddingData)
	elemType := parseTensorElementType(embeddingDataType)

	// Create column expression
	columnExpr := thriftapi.NewColumnExpr()
	columnExpr.ColumnName = []string{vectorColumnName}
	columnExpr.Star = false

	// Create embedding data - flatten the tensor into one array. `tensorData`
	// holds one row per token for the multi-vector shapes, and the engine
	// splits the buffer by the column's dimension, so every token has to be
	// present: writing only `tensorData[0]` silently reduced a multi-token
	// query to its first token, and MaxSim then summed a single row and ranked
	// every document by a one-token match.
	data := thriftapi.NewEmbeddingData()
	data.F64ArrayValue = flattenTensorRows(tensorData)

	matchTensorExpr := thriftapi.NewMatchTensorExpr()
	matchTensorExpr.SearchMethod = methodType
	matchTensorExpr.ColumnExpr = columnExpr
	matchTensorExpr.EmbeddingDataType = elemType
	matchTensorExpr.EmbeddingData = data
	matchTensorExpr.ExtraOptions = extraOption
	matchTensorExpr.FilterExpr = filterExpr

	return matchTensorExpr
}

func convertTensorData(embeddingData interface{}) [][]float64 {
	switch v := embeddingData.(type) {
	case [][]float64:
		return v
	case []float64:
		return [][]float64{v}
	case []float32:
		inner := make([]float64, len(v))
		for i, val := range v {
			inner[i] = float64(val)
		}
		return [][]float64{inner}
	case [][]float32:
		tensorData := make([][]float64, len(v))
		for i, inner := range v {
			tensorData[i] = make([]float64, len(inner))
			for j, val := range inner {
				tensorData[i][j] = float64(val)
			}
		}
		return tensorData
	case Float64Vector:
		return [][]float64{[]float64(v)}
	case Float32Vector:
		inner := make([]float64, len(v))
		for i, val := range v {
			inner[i] = float64(val)
		}
		return [][]float64{inner}
	case [][][]float32:
		return [][]float64{flattenTensor3D(v)}
	case [][][]float64:
		return [][]float64{flattenTensor3D(v)}
	default:
		return [][]float64{}
	}
}

func parseTensorElementType(embeddingDataType string) thriftapi.ElementType {
	switch strings.ToLower(embeddingDataType) {
	case "bit":
		return thriftapi.ElementType_ElementBit
	case "uint8":
		return thriftapi.ElementType_ElementUInt8
	case "int8":
		return thriftapi.ElementType_ElementInt8
	case "int16":
		return thriftapi.ElementType_ElementInt16
	case "int", "int32":
		return thriftapi.ElementType_ElementInt32
	case "int64":
		return thriftapi.ElementType_ElementInt64
	case "float", "float32":
		return thriftapi.ElementType_ElementFloat32
	case "double", "float64":
		return thriftapi.ElementType_ElementFloat64
	case "float16":
		return thriftapi.ElementType_ElementFloat16
	case "bfloat16":
		return thriftapi.ElementType_ElementBFloat16
	default:
		return thriftapi.ElementType_ElementFloat32
	}
}

func flattenTensorRows(tensorData [][]float64) []float64 {
	if len(tensorData) == 0 {
		return nil
	}
	if len(tensorData) == 1 {
		return tensorData[0]
	}
	flat := make([]float64, 0, len(tensorData)*len(tensorData[0]))
	for _, row := range tensorData {
		flat = append(flat, row...)
	}
	return flat
}

func flattenTensor3D[T ~float32 | ~float64](v [][][]T) []float64 {
	totalLen := 0
	for _, dim1 := range v {
		for _, dim2 := range dim1 {
			totalLen += len(dim2)
		}
	}
	flattened := make([]float64, 0, totalLen)
	for _, dim1 := range v {
		for _, dim2 := range dim1 {
			for _, val := range dim2 {
				flattened = append(flattened, float64(val))
			}
		}
	}
	return flattened
}
