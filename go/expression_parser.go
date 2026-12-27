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
	"reflect"
	"regexp"
	"strconv"
	"strings"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// ExpressionType represents the type of expression
type ExpressionType int

const (
	ExprTypeUnknown ExpressionType = iota
	ExprTypeColumn
	ExprTypeConstant
	ExprTypeFunction
	ExprTypeBinary
	ExprTypeUnary
	ExprTypeStar
	ExprTypeCast
	ExprTypeIn
	ExprTypeBetween
	ExprTypeParen
	ExprTypeLike
	ExprTypeNotLike
	// ExprTypeIsNull is `col IS NULL`; `IS NOT NULL` is the same type with
	// InType set to false (the field already distinguishes IN from NOT IN).
	ExprTypeIsNull
)

// Expression represents a parsed expression
type Expression struct {
	Type         ExpressionType
	ColumnName   []string
	Constant     *thriftapi.ConstantExpr
	FunctionName string
	Arguments    []*Expression
	Operator     string
	Left         *Expression
	Right        *Expression
	IsStar       bool
	Alias        string
	CastType     *thriftapi.DataType
	InValues     []*Expression
	InType       bool // true for IN, false for NOT IN
	Distinct     bool // true if this argument has DISTINCT modifier
}

// ParseExpr parses an expression string and returns a ParsedExpr
func ParseExpr(expr string) (*thriftapi.ParsedExpr, error) {
	if expr == "" {
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "Empty expression")
	}

	// Check for AS alias at the top level
	alias := ""
	if asExpr, aliasPart, found := splitByAlias(expr); found {
		expr = asExpr
		alias = aliasPart
	}

	// Parse the expression
	parsedExpr, err := parseExpressionInternal(expr)
	if err != nil {
		return nil, err
	}

	// Set alias if present
	parsedExpr.Alias = alias

	// Convert to thrift ParsedExpr
	return convertToThriftParsedExpr(parsedExpr)
}

// parseExpressionInternal parses an expression string into an Expression struct
func parseExpressionInternal(expr string) (*Expression, error) {
	expr = strings.TrimSpace(expr)
	if exp, err, handled := parsePrimarySpecial(expr); handled {
		return exp, err
	}
	if exp, err, handled := parseLogicalExpression(expr); handled {
		return exp, err
	}
	if exp, err, handled := parsePredicateExpression(expr); handled {
		return exp, err
	}
	if exp, err, handled := parseArithmeticExpression(expr); handled {
		return exp, err
	}
	return parseAtomExpression(expr)
}

func parsePrimarySpecial(expr string) (*Expression, error, bool) {
	// Check for star
	if expr == "*" {
		return &Expression{Type: ExprTypeStar, IsStar: true}, nil, true
	}

	// A standalone CAST ends at the closing parenthesis of its argument.
	if strings.HasPrefix(strings.ToUpper(expr), "CAST(") && findTopLevelOperator(expr, ")") == len(expr)-1 {
		exp, err := parseCastExpression(expr)
		return exp, err, true
	}

	// Check for CASE WHEN expression
	if strings.HasPrefix(strings.ToUpper(expr), "CASE ") {
		exp, err := parseCaseWhenExpression(expr)
		return exp, err, true
	}

	// Check for parentheses - only remove if the entire expression is wrapped
	// and parentheses are balanced
	if strings.HasPrefix(expr, "(") && strings.HasSuffix(expr, ")") {
		// Check if the outer parentheses are matched (not just prefix/suffix)
		if isBalancedParentheses(expr) && isOuterParentheses(expr) {
			// Remove outer parentheses and parse inner
			exp, err := parseExpressionInternal(expr[1 : len(expr)-1])
			return exp, err, true
		}
	}
	return nil, nil, false
}

func parseLogicalExpression(expr string) (*Expression, error, bool) {
	// Check for binary operators with lowest precedence (must be before IN/BETWEEN)
	//
	// This split has to come before the unary NOT handling below: NOT binds
	// tighter, so its operand is one expression. Parsing NOT first turned
	// "a AND NOT (b) AND c" into "a AND NOT (b AND c)", dropping the "c" clause.
	for _, op := range []string{"OR", "AND"} {
		if left, right, found := splitByOperator(expr, op); found {
			return &Expression{
				Type:     ExprTypeBinary,
				Operator: strings.ToLower(op),
				Left:     left,
				Right:    right,
			}, nil, true
		}
	}

	// Check for unary NOT with ! operator
	if strings.HasPrefix(expr, "!") {
		inner, err := parseExpressionInternal(expr[1:])
		if err != nil {
			return nil, err, true
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "not",
			Left:     inner,
		}, nil, true
	}

	// Check for unary NOT keyword (must be before comparison operators: the
	// operand of NOT is a comparison, e.g. "NOT a = 1")
	if strings.HasPrefix(strings.ToUpper(expr), "NOT ") {
		inner, err := parseExpressionInternal(expr[4:])
		if err != nil {
			return nil, err, true
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "not",
			Left:     inner,
		}, nil, true
	}
	return nil, nil, false
}

func parsePredicateExpression(expr string) (*Expression, error, bool) {
	// Check for comparison operators
	for _, op := range []string{">=", "<=", "!=", "<>", ">", "<", "="} {
		if left, right, found := splitByOperator(expr, op); found {
			return &Expression{
				Type:     ExprTypeBinary,
				Operator: op,
				Left:     left,
				Right:    right,
			}, nil, true
		}
	}

	// Parse predicates whose operands can include NULL checks and arithmetic.
	if inExpr := parseInExpression(expr); inExpr != nil {
		return inExpr, nil, true
	}

	if betweenExpr := parseBetweenExpression(expr); betweenExpr != nil {
		return betweenExpr, nil, true
	}

	if likeExpr := parseLikeExpression(expr); likeExpr != nil {
		return likeExpr, nil, true
	}

	// IS NULL and IS NOT NULL bind more tightly than comparisons and less
	// tightly than arithmetic, so a + 1 IS NULL tests the sum.
	if isExpr := parseIsNullExpression(expr); isExpr != nil {
		return isExpr, nil, true
	}
	return nil, nil, false
}

func parseArithmeticExpression(expr string) (*Expression, error, bool) {
	// Check for arithmetic operators, lowest precedence group first. Operators
	// of equal precedence are left associative, so "c1 - c2 - c3" is
	// "(c1 - c2) - c3": split at the rightmost operator of the group.
	for _, ops := range [][]string{{"+", "-"}, {"*", "/", "%"}} {
		if left, right, op, found := splitByLastOperator(expr, ops); found {
			return &Expression{
				Type:     ExprTypeBinary,
				Operator: op,
				Left:     left,
				Right:    right,
			}, nil, true
		}
	}

	// Check for unary minus
	if strings.HasPrefix(expr, "-") {
		inner, err := parseExpressionInternal(expr[1:])
		if err != nil {
			return nil, err, true
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "-",
			Left:     inner,
		}, nil, true
	}
	return nil, nil, false
}

func parseAtomExpression(expr string) (*Expression, error) {
	// Check for function call
	if isFunctionCall(expr) {
		return parseFunctionCall(expr)
	}

	// Try to parse as constant first (handles null, true, false, etc.)
	constant, err := parseConstant(expr)
	if err == nil {
		return &Expression{
			Type:     ExprTypeConstant,
			Constant: constant,
		}, nil
	}

	// Check for column reference
	if isColumnReference(expr) {
		return parseColumnReference(expr)
	}

	return nil, NewInfinityException(int(ErrorCodeInvalidExpression), fmt.Sprintf("Unable to parse expression: %s", expr))
}

// parseCastExpression parses a CAST expression
func parseCastExpression(expr string) (*Expression, error) {
	// CAST(expr AS type)
	expr = strings.TrimSpace(expr[5 : len(expr)-1]) // Remove "CAST(" and ")"

	// Find the AS keyword outside nested expressions and string literals.
	asIdx := findTopLevelOperator(expr, " AS ")
	if asIdx == -1 {
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "Invalid CAST expression, missing AS keyword")
	}

	innerExpr := strings.TrimSpace(expr[:asIdx])
	targetType := strings.TrimSpace(expr[asIdx+4:])

	// Parse the inner expression
	parsedInner, err := parseExpressionInternal(innerExpr)
	if err != nil {
		return nil, err
	}

	// Map target type to thrift DataType
	dataType := mapSQLTypeToDataType(targetType)

	return &Expression{
		Type:     ExprTypeCast,
		Left:     parsedInner,
		CastType: dataType,
	}, nil
}

// parseCaseWhenExpression parses a CASE WHEN expression
// Syntax: CASE WHEN condition1 THEN result1 [WHEN condition2 THEN result2 ...] [ELSE default_result] END
func parseCaseWhenExpression(expr string) (*Expression, error) {
	exprUpper := strings.ToUpper(expr)

	// Verify it starts with CASE and ends with END
	if !strings.HasPrefix(exprUpper, "CASE ") || !strings.HasSuffix(exprUpper, " END") {
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "Invalid CASE WHEN expression")
	}

	// Remove CASE and END
	inner := strings.TrimSpace(expr[5 : len(expr)-3])

	// Parse WHEN clauses and optional ELSE
	args := []*Expression{}
	remaining := inner
	for {
		remaining = strings.TrimSpace(remaining)
		remainingUpper := strings.ToUpper(remaining)

		// Find the next WHEN or ELSE
		whenIdx := strings.Index(remainingUpper, "WHEN ")
		elseIdx := strings.Index(remainingUpper, "ELSE ")

		if whenIdx != -1 && (elseIdx == -1 || whenIdx < elseIdx) {
			clause, rest, err := parseCaseWhenClause(remaining[whenIdx+5:])
			if err != nil {
				return nil, err
			}
			args = append(args, clause)
			remaining = rest
			continue
		}
		if elseIdx != -1 {
			clause, err := parseCaseElseClause(remaining[elseIdx+5:])
			if err != nil {
				return nil, err
			}
			args = append(args, clause)
		}
		break
	}

	return &Expression{
		Type:         ExprTypeFunction,
		FunctionName: "case",
		Arguments:    args,
	}, nil
}

func parseCaseWhenClause(content string) (*Expression, string, error) {
	whenContent := strings.TrimSpace(content)
	// Find THEN
	thenIdx := strings.Index(strings.ToUpper(whenContent), " THEN ")
	if thenIdx == -1 {
		return nil, "", NewInfinityException(int(ErrorCodeInvalidExpression), "Invalid CASE WHEN: missing THEN")
	}

	condition := strings.TrimSpace(whenContent[:thenIdx])
	remaining := strings.TrimSpace(whenContent[thenIdx+6:])

	// Find the end of the result (next WHEN, ELSE, or end)
	resultEnd := len(remaining)
	nextWhenIdx := strings.Index(strings.ToUpper(remaining), "WHEN ")
	nextElseIdx := strings.Index(strings.ToUpper(remaining), "ELSE ")
	if nextWhenIdx != -1 && nextWhenIdx < resultEnd {
		resultEnd = nextWhenIdx
	}
	if nextElseIdx != -1 && nextElseIdx < resultEnd {
		resultEnd = nextElseIdx
	}

	result := strings.TrimSpace(remaining[:resultEnd])
	remaining = remaining[resultEnd:]

	// Parse condition and result
	parsedCondition, err := parseExpressionInternal(condition)
	if err != nil {
		return nil, "", err
	}
	parsedResult, err := parseExpressionInternal(result)
	if err != nil {
		return nil, "", err
	}

	// Store as a "when" function with condition and result
	whenClause := &Expression{
		Type:         ExprTypeFunction,
		FunctionName: "when",
		Arguments:    []*Expression{parsedCondition, parsedResult},
	}
	return whenClause, remaining, nil
}

func parseCaseElseClause(content string) (*Expression, error) {
	// Parse ELSE clause
	elseContent := strings.TrimSpace(content)
	elseExpr, err := parseExpressionInternal(elseContent)
	if err != nil {
		return nil, err
	}
	// Store as an "else" function
	return &Expression{
		Type:         ExprTypeFunction,
		FunctionName: "else",
		Arguments:    []*Expression{elseExpr},
	}, nil
}

// parseInExpression parses an IN or NOT IN expression
func parseInExpression(expr string) *Expression {
	// Check for NOT IN
	notInIdx := findTopLevelOperator(expr, " NOT IN ")
	if notInIdx != -1 {
		leftExpr := strings.TrimSpace(expr[:notInIdx])
		valuesStr := strings.TrimSpace(expr[notInIdx+8:])

		left, err := parseExpressionInternal(leftExpr)
		if err != nil {
			return nil
		}

		values := parseInValues(valuesStr)

		return &Expression{
			Type:     ExprTypeIn,
			Left:     left,
			InValues: values,
			InType:   false,
		}
	}

	// Check for IN
	inIdx := findTopLevelOperator(expr, " IN ")
	if inIdx != -1 {
		leftExpr := strings.TrimSpace(expr[:inIdx])
		valuesStr := strings.TrimSpace(expr[inIdx+4:])

		left, err := parseExpressionInternal(leftExpr)
		if err != nil {
			return nil
		}

		values := parseInValues(valuesStr)

		return &Expression{
			Type:     ExprTypeIn,
			Left:     left,
			InValues: values,
			InType:   true,
		}
	}

	return nil
}

// parseInValues parses the values in an IN expression
func parseInValues(valuesStr string) []*Expression {
	// Remove parentheses
	valuesStr = strings.TrimSpace(valuesStr)
	if strings.HasPrefix(valuesStr, "(") && strings.HasSuffix(valuesStr, ")") {
		valuesStr = valuesStr[1 : len(valuesStr)-1]
	}

	values := []*Expression{}
	parts := splitByComma(valuesStr)
	for _, part := range parts {
		expr, err := parseExpressionInternal(part)
		if err == nil {
			values = append(values, expr)
		}
	}

	return values
}

// parseBetweenExpression parses a BETWEEN expression
func parseBetweenExpression(expr string) *Expression {
	betweenIdx := findTopLevelOperator(expr, " BETWEEN ")
	if betweenIdx == -1 {
		return nil
	}

	value, err := parseExpressionInternal(expr[:betweenIdx])
	if err != nil {
		return nil
	}

	// Both bounds must parse. An AND inside a CASE leaves an incomplete bound.
	bounds := expr[betweenIdx+len(" BETWEEN "):]
	lower, upper, found := splitByOperator(bounds, "AND")
	if !found {
		return nil
	}

	return &Expression{
		Type:      ExprTypeBetween,
		Left:      value,
		Arguments: []*Expression{lower, upper},
	}
}

// parseLikeExpression parses a LIKE or NOT LIKE expression
func parseLikeExpression(expr string) *Expression {
	// Check for NOT LIKE first (must come before LIKE)
	notLikeIdx := findTopLevelOperator(expr, " NOT LIKE ")
	if notLikeIdx != -1 {
		leftExpr := strings.TrimSpace(expr[:notLikeIdx])
		patternExpr := strings.TrimSpace(expr[notLikeIdx+10:])
		left, err1 := parseExpressionInternal(leftExpr)
		pattern, err2 := parseExpressionInternal(patternExpr)
		if err1 == nil && err2 == nil {
			return &Expression{
				Type:      ExprTypeNotLike,
				Left:      left,
				Arguments: []*Expression{pattern},
			}
		}
	}

	// Check for LIKE
	likeIdx := findTopLevelOperator(expr, " LIKE ")
	if likeIdx != -1 {
		leftExpr := strings.TrimSpace(expr[:likeIdx])
		patternExpr := strings.TrimSpace(expr[likeIdx+6:])
		left, err1 := parseExpressionInternal(leftExpr)
		pattern, err2 := parseExpressionInternal(patternExpr)
		if err1 == nil && err2 == nil {
			return &Expression{
				Type:      ExprTypeLike,
				Left:      left,
				Arguments: []*Expression{pattern},
			}
		}
	}

	return nil
}

// parseIsNullExpression parses `expr IS NULL` / `expr IS NOT NULL`.
//
// Only the NULL forms are accepted: the reference rejects `IS TRUE`,
// `IS FALSE` and `IS UNKNOWN` (`utils.py` in the Python SDK does the same), so
// matching anything else here would let a predicate through that the server
// cannot answer.
func parseIsNullExpression(expr string) *Expression {
	exprUpper := strings.ToUpper(strings.TrimSpace(expr))
	// `IS NOT NULL` first: it contains `IS NULL` as a suffix.
	for _, form := range []struct {
		suffix string
		isNull bool
	}{
		{" IS NOT NULL", false},
		{" IS NULL", true},
	} {
		if !strings.HasSuffix(exprUpper, form.suffix) {
			continue
		}
		leftText := strings.TrimSpace(expr[:len(expr)-len(form.suffix)])
		if leftText == "" {
			return nil
		}
		left, err := parseExpressionInternal(leftText)
		if err != nil {
			return nil
		}
		return &Expression{
			Type:   ExprTypeIsNull,
			Left:   left,
			InType: form.isNull,
		}
	}
	return nil
}

// findTopLevelOperator finds an operator at the top level (not inside quotes or parentheses)
func findTopLevelOperator(expr, op string) int {
	parenCount := 0
	inSingle := false
	inDouble := false
	for i := 0; i <= len(expr)-len(op); i++ {
		ch := expr[i]
		inSingle, inDouble, parenCount = updateTopLevelState(ch, inSingle, inDouble, parenCount)
		if !inSingle && !inDouble && parenCount == 0 && strings.EqualFold(expr[i:i+len(op)], op) {
			return i
		}
	}
	return -1
}

func updateTopLevelState(ch byte, inSingle, inDouble bool, parenCount int) (bool, bool, int) {
	switch ch {
	case '\'':
		if !inDouble {
			inSingle = !inSingle
		}
	case '"':
		if !inSingle {
			inDouble = !inDouble
		}
	case '(':
		if !inSingle && !inDouble {
			parenCount++
		}
	case ')':
		if !inSingle && !inDouble {
			parenCount--
		}
	}
	return inSingle, inDouble, parenCount
}

// stringPtr returns a pointer to a string
func stringPtr(s string) *string {
	return &s
}

// isFunctionCall checks if the expression is a function call
func isFunctionCall(expr string) bool {
	// Match pattern: name(...)
	pattern := regexp.MustCompile(`^[a-zA-Z_][a-zA-Z0-9_]*\s*\(`)
	return pattern.MatchString(expr) && strings.HasSuffix(expr, ")")
}

// parseFunctionCall parses a function call expression
func parseFunctionCall(expr string) (*Expression, error) {
	// Find the opening parenthesis
	openIdx := strings.Index(expr, "(")
	if openIdx == -1 {
		return nil, fmt.Errorf("invalid function call")
	}

	funcName := strings.TrimSpace(expr[:openIdx])
	argsStr := strings.TrimSpace(expr[openIdx+1 : len(expr)-1])

	args := []*Expression{}
	if argsStr != "" {
		// Special handling for filter_fulltext and filter_text functions
		// These functions have a field list as first argument that contains commas
		// which should NOT be treated as argument separators
		if strings.ToLower(funcName) == "filter_fulltext" || strings.ToLower(funcName) == "filter_text" {
			// For filter_fulltext/filter_text, the format is: filter_fulltext('fields', 'matching_text'[, 'options'])
			// The first argument is a field list like 'f1^10,f2^5' - treat it as a quoted string constant
			argParts := splitFilterFunctionArgs(argsStr)
			for i, part := range argParts {
				part = strings.TrimSpace(part)
				var arg *Expression
				var err error
				if i == 0 {
					// First argument (field list) - treat as string constant since it contains ^ operators
					arg = &Expression{
						Type:     ExprTypeConstant,
						Constant: parseStringConstant(part),
					}
				} else {
					arg, err = parseExpressionInternal(part)
					if err != nil {
						return nil, err
					}
				}
				args = append(args, arg)
			}
		} else {
			argParts := splitByComma(argsStr)
			for i, part := range argParts {
				part = strings.TrimSpace(part)
				// Check for DISTINCT keyword (only valid as first argument modifier for aggregate functions)
				if i == 0 && strings.HasPrefix(strings.ToUpper(part), "DISTINCT ") {
					// Parse the expression after DISTINCT
					distinctExpr := strings.TrimSpace(part[9:])
					arg, err := parseExpressionInternal(distinctExpr)
					if err != nil {
						return nil, err
					}
					// Mark this argument as DISTINCT
					arg.Distinct = true
					args = append(args, arg)
				} else {
					arg, err := parseExpressionInternal(part)
					if err != nil {
						return nil, err
					}
					args = append(args, arg)
				}
			}
		}
	}

	return &Expression{
		Type:         ExprTypeFunction,
		FunctionName: strings.ToLower(funcName),
		Arguments:    args,
	}, nil
}

// isColumnReference checks if the expression is a column reference
func isColumnReference(expr string) bool {
	// Column reference: name, table.name, db.table.name
	pattern := regexp.MustCompile(`^[a-zA-Z_][a-zA-Z0-9_]*(\.[a-zA-Z_][a-zA-Z0-9_]*)*$`)
	return pattern.MatchString(expr)
}

// splitFilterFunctionArgs splits arguments for filter_fulltext/filter_text functions
// These functions have a specific format: 'field1^10,field2^5', 'matching_text'[, options]
// The first argument can contain commas within the quoted string
func splitFilterFunctionArgs(argsStr string) []string {
	var result []string
	var current strings.Builder
	inQuote := false
	quoteChar := rune(0)
	depth := 0

	for i := 0; i < len(argsStr); i++ {
		c := argsStr[i]
		if handled := applyFilterQuote(argsStr, i, c, &inQuote, &quoteChar, &current); handled {
			continue
		}
		if !inQuote && c == '(' {
			depth++
			current.WriteByte(c)
		} else if !inQuote && c == ')' {
			depth--
			current.WriteByte(c)
		} else if !inQuote && depth == 0 && c == ',' {
			result = append(result, current.String())
			current.Reset()
		} else {
			current.WriteByte(c)
		}
	}

	if current.Len() > 0 {
		result = append(result, current.String())
	}

	return result
}

func applyFilterQuote(args string, i int, c byte, inQuote *bool, quoteChar *rune, current *strings.Builder) bool {
	if !*inQuote && (c == '\'' || c == '"') {
		*inQuote = true
		*quoteChar = rune(c)
		current.WriteByte(c)
		return true
	}
	if *inQuote && rune(c) == *quoteChar {
		if i > 0 && args[i-1] == '\\' {
			current.WriteByte(c)
			return true
		}
		*inQuote = false
		current.WriteByte(c)
		return true
	}
	return false
}

// parseStringConstant parses a string constant and returns a ConstantExpr
func parseStringConstant(s string) *thriftapi.ConstantExpr {
	// Remove surrounding quotes if present
	s = strings.TrimSpace(s)
	if len(s) >= 2 {
		if (s[0] == '\'' && s[len(s)-1] == '\'') || (s[0] == '"' && s[len(s)-1] == '"') {
			s = s[1 : len(s)-1]
		}
	}
	// Unescape any escaped quotes
	s = strings.ReplaceAll(s, "\\'", "'")
	s = strings.ReplaceAll(s, "\\\"", "\"")
	return &thriftapi.ConstantExpr{
		LiteralType: thriftapi.LiteralType_String,
		StrValue:    &s,
	}
}

// parseColumnReference parses a column reference
func parseColumnReference(expr string) (*Expression, error) {
	parts := strings.Split(expr, ".")

	// Check for special columns
	specialColumns := map[string]bool{
		"_row_id":             true,
		"_create_timestamp":   true,
		"_delete_timestamp":   true,
		"_score":              true,
		"_similarity":         true,
		"_distance":           true,
		"_score_factors":      true,
		"_similarity_factors": true,
		"_distance_factors":   true,
	}

	if len(parts) == 1 && specialColumns[strings.ToLower(parts[0])] {
		// Special column, treat as function call
		return &Expression{
			Type:         ExprTypeFunction,
			FunctionName: strings.ToLower(parts[0]),
			Arguments:    []*Expression{},
		}, nil
	}

	return &Expression{
		Type:       ExprTypeColumn,
		ColumnName: parts,
	}, nil
}

// parseConstant parses a constant value
func parseConstant(expr string) (*thriftapi.ConstantExpr, error) {
	expr = strings.TrimSpace(expr)

	// Try boolean
	lower := strings.ToLower(expr)
	if lower == "true" {
		trueVal := true
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_Boolean,
			BoolValue:   &trueVal,
		}, nil
	}
	if lower == "false" {
		falseVal := false
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_Boolean,
			BoolValue:   &falseVal,
		}, nil
	}
	if lower == "null" {
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_Null,
		}, nil
	}

	// Try integer
	if intVal, err := strconv.ParseInt(expr, 10, 64); err == nil {
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_Int64,
			I64Value:    &intVal,
		}, nil
	}

	// Try float
	if floatVal, err := strconv.ParseFloat(expr, 64); err == nil {
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_Double,
			F64Value:    &floatVal,
		}, nil
	}

	// Try string literal (single or double quotes)
	if len(expr) >= 2 && ((strings.HasPrefix(expr, "'") && strings.HasSuffix(expr, "'")) ||
		(strings.HasPrefix(expr, "\"") && strings.HasSuffix(expr, "\""))) {
		strVal := unescapeStringLiteral(expr)
		return &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_String,
			StrValue:    &strVal,
		}, nil
	}

	return nil, fmt.Errorf("unable to parse constant: %s", expr)
}

// unescapeStringLiteral returns the text of a quoted literal with the doubled
// quote characters folded back into one. QuoteStringLiteral escapes a quote by
// doubling it and splitByOperator steps over the pair, but parseConstant used to
// hand the pair on untouched, so a value with a quote in it never compared
// equal to anything.
//
// quoted must be a complete literal: at least two characters long and opened
// and closed by the same quote character. Both ends are sliced off unchecked,
// so an empty string or a lone quote would panic; parseConstant checks for
// that before calling.
func unescapeStringLiteral(quoted string) string {
	pair := string([]byte{quoted[0], quoted[0]})
	return strings.ReplaceAll(quoted[1:len(quoted)-1], pair, string(quoted[0]))
}

// splitByOperator splits an expression by an operator, respecting parentheses and string literals
func splitByOperator(expr, op string) (*Expression, *Expression, bool) {
	expr = strings.TrimSpace(expr)
	opLen := len(op)

	// Check if this is a word operator (AND, OR) or a symbol operator (+, -, etc.)
	isWordOp := opLen > 1 && isAlpha(op[0])

	parenCount := 0
	inString := false
	stringQuote := byte(0)

	for i := 0; i <= len(expr)-opLen; i++ {
		ch := expr[i]

		// Handle string literals
		action, nextInString, nextQuote := splitQuoteAction(expr, i, inString, stringQuote)
		if action != quoteActionNone {
			if action == quoteActionEscaped {
				i++ // Skip the next quote
			}
			inString, stringQuote = nextInString, nextQuote
			continue
		}

		// Skip processing when inside a string literal
		if inString {
			continue
		}

		if ch == '(' {
			parenCount++
		} else if ch == ')' {
			parenCount--
		} else if parenCount == 0 {
			if operatorMatchesAt(expr, op, i, isWordOp) {
				if left, right, found := parseSplitPair(expr[:i], expr[i+opLen:]); found {
					return left, right, true
				}
			}
		}
	}

	return nil, nil, false
}

const (
	quoteActionNone = iota
	quoteActionEnter
	quoteActionLeave
	quoteActionEscaped
)

func splitQuoteAction(expr string, i int, inString bool, stringQuote byte) (int, bool, byte) {
	ch := expr[i]
	if !inString && (ch == '\'' || ch == '"') {
		return quoteActionEnter, true, ch
	}
	if inString && ch == stringQuote {
		if i+1 < len(expr) && expr[i+1] == stringQuote {
			return quoteActionEscaped, true, stringQuote
		}
		return quoteActionLeave, false, 0
	}
	return quoteActionNone, inString, stringQuote
}

func operatorMatchesAt(expr, op string, i int, isWordOp bool) bool {
	if !strings.EqualFold(expr[i:i+len(op)], op) {
		return false
	}
	if isWordOp {
		// For word operators, make sure it's not part of a larger word
		// For example, AND should not match ANDROID
		if i+len(op) < len(expr) && isAlphaNum(expr[i+len(op)]) {
			return false
		}
		if i > 0 && isAlphaNum(expr[i-1]) {
			return false
		}
	}
	return true
}

func parseSplitPair(leftExpr, rightExpr string) (*Expression, *Expression, bool) {
	left, err1 := parseExpressionInternal(strings.TrimSpace(leftExpr))
	right, err2 := parseExpressionInternal(strings.TrimSpace(rightExpr))
	if err1 == nil && err2 == nil {
		return left, right, true
	}
	return nil, nil, false
}

// splitByLastOperator splits an expression at the rightmost top-level
// occurrence of any of the given single-character operators, respecting
// parentheses and string literals. Splitting at the rightmost operator makes
// operators of equal precedence left associative.
func splitByLastOperator(expr string, ops []string) (*Expression, *Expression, string, bool) {
	expr = strings.TrimSpace(expr)
	positions := lastOperatorPositions(expr, ops)

	// Try the rightmost operator first. An operator that leaves an
	// unparsable side, such as the unary minus in "c1 - -5", is skipped.
	for j := len(positions) - 1; j >= 0; j-- {
		i := positions[j]
		left, right, found := parseSplitPair(expr[:i], expr[i+1:])
		if found {
			return left, right, string(expr[i]), true
		}
	}

	return nil, nil, "", false
}

func lastOperatorPositions(expr string, ops []string) []int {
	var positions []int
	parenCount := 0
	inString := false
	stringQuote := byte(0)

	for i := 0; i < len(expr); i++ {
		ch := expr[i]

		// Handle string literals
		if !inString && (ch == '\'' || ch == '"') {
			inString = true
			stringQuote = ch
			continue
		} else if inString && ch == stringQuote {
			// Check for escaped quote (e.g., 'it''s')
			if i+1 < len(expr) && expr[i+1] == stringQuote {
				i++ // Skip the next quote
				continue
			}
			inString = false
			stringQuote = 0
			continue
		}

		// Skip processing when inside a string literal
		if inString {
			continue
		}

		if ch == '(' {
			parenCount++
		} else if ch == ')' {
			parenCount--
		} else if parenCount == 0 {
			for _, op := range ops {
				if ch == op[0] {
					positions = append(positions, i)
					break
				}
			}
		}
	}
	return positions
}

// isAlpha checks if a byte is an alphabetic character
func isAlpha(ch byte) bool {
	return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z')
}

// splitByAlias splits an expression by the AS keyword for aliasing
// Returns the expression without alias, the alias name, and true if found
func splitByAlias(expr string) (string, string, bool) {
	expr = strings.TrimSpace(expr)
	exprUpper := strings.ToUpper(expr)

	// Find AS keyword at top level (not inside parentheses)
	parenCount := 0
	for i := 0; i <= len(expr)-4; i++ {
		if expr[i] == '(' {
			parenCount++
		} else if expr[i] == ')' {
			parenCount--
		} else if parenCount == 0 {
			// Check for " AS " with word boundaries
			if i+4 <= len(expr) && exprUpper[i:i+4] == " AS " {
				// " AS " is already a unique pattern with spaces, no need for extra boundary check

				leftExpr := strings.TrimSpace(expr[:i])
				aliasExpr := strings.TrimSpace(expr[i+4:])

				// The alias should be a valid identifier
				if aliasExpr != "" && isColumnReference(aliasExpr) {
					return leftExpr, aliasExpr, true
				}
			}
		}
	}

	return expr, "", false
}

// splitByComma splits a string by commas, respecting parentheses and string literals
func splitByComma(expr string) []string {
	parts := []string{}
	current := ""
	parenCount := 0
	inString := false
	stringQuote := rune(0)

	runes := []rune(expr)
	for i := 0; i < len(runes); i++ {
		ch := runes[i]
		// Handle string literals. Compare the rune itself: byte(ch) kept only
		// the low 8 bits, so every character whose code point ends in 0x27 or
		// 0x22 (大 is U+5927, 性 is U+6027) closed the literal it appeared in.
		// A doubled quote is the escape QuoteStringLiteral emits, not the end
		// of the literal; both quotes stay in the text for parseConstant.
		var doubled bool
		inString, stringQuote, doubled = advanceCommaQuote(runes, i, inString, stringQuote)
		if doubled {
			current += string(ch) + string(ch)
			i++
			continue
		}

		if ch == '(' && !inString {
			parenCount++
		} else if ch == ')' && !inString {
			parenCount--
		}

		if ch == ',' && parenCount == 0 && !inString {
			parts = append(parts, strings.TrimSpace(current))
			current = ""
		} else {
			current += string(ch)
		}
	}

	if current != "" {
		parts = append(parts, strings.TrimSpace(current))
	}

	return parts
}

func advanceCommaQuote(runes []rune, i int, inString bool, stringQuote rune) (bool, rune, bool) {
	ch := runes[i]
	if !inString && (ch == '\'' || ch == '"') {
		return true, ch, false
	}
	if inString && ch == stringQuote {
		if i+1 < len(runes) && runes[i+1] == stringQuote {
			return inString, stringQuote, true
		}
		return false, 0, false
	}
	return inString, stringQuote, false
}

// isAlphaNum checks if a character is alphanumeric
func isAlphaNum(ch byte) bool {
	return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '_'
}

// isBalancedParentheses checks if all parentheses in the expression are balanced.
// Parentheses inside string literals are text, not grouping, so they are skipped
// the same way splitByOperator skips them.
func isBalancedParentheses(expr string) bool {
	count := 0
	balanced := true
	scanOutsideStringLiterals(expr, func(_ int, ch byte) bool {
		if ch == '(' {
			count++
		} else if ch == ')' {
			count--
			if count < 0 {
				balanced = false
				return false
			}
		}
		return true
	})
	return balanced && count == 0
}

// isOuterParentheses checks if the first and last parentheses are a matching pair
// that wraps the entire expression (not just prefix/suffix of sub-expressions)
func isOuterParentheses(expr string) bool {
	if !strings.HasPrefix(expr, "(") || !strings.HasSuffix(expr, ")") {
		return false
	}

	// Track parentheses depth - the outermost pair should close at the end
	depth := 0
	outer := true
	scanOutsideStringLiterals(expr, func(i int, ch byte) bool {
		if ch == '(' {
			depth++
		} else if ch == ')' {
			depth--
			// If we close back to 0 before the end, the outer parens don't match
			if depth == 0 && i < len(expr)-1 {
				outer = false
				return false
			}
		}
		return true
	})
	return outer && depth == 0
}

// scanOutsideStringLiterals calls visit for every byte of expr that is not part
// of a string literal. Literals are delimited by ' or ", and a doubled quote
// inside a literal is an escaped quote, as in splitByOperator.
// Scanning stops when visit returns false. Quotes and parentheses are ASCII, so
// a byte scan never splits a multi-byte rune that could be mistaken for them.
func scanOutsideStringLiterals(expr string, visit func(i int, ch byte) bool) {
	inString := false
	stringQuote := byte(0)
	for i := 0; i < len(expr); i++ {
		ch := expr[i]
		if inString {
			if ch == stringQuote {
				if i+1 < len(expr) && expr[i+1] == stringQuote {
					i++ // Skip the escaped quote
					continue
				}
				inString = false
				stringQuote = 0
			}
			continue
		}
		if ch == '\'' || ch == '"' {
			inString = true
			stringQuote = ch
			continue
		}
		if !visit(i, ch) {
			return
		}
	}
}

// mapSQLTypeToDataType maps SQL type names to thrift DataType
func mapSQLTypeToDataType(typeName string) *thriftapi.DataType {
	typeName = strings.ToUpper(typeName)

	dataType := &thriftapi.DataType{}
	physicalType := &thriftapi.PhysicalType{}

	switch typeName {
	case "INT", "INTEGER":
		dataType.LogicType = thriftapi.LogicType_Integer
		physicalType.NumberType = &thriftapi.NumberType{}
	case "TINYINT":
		dataType.LogicType = thriftapi.LogicType_TinyInt
		physicalType.NumberType = &thriftapi.NumberType{}
	case "SMALLINT":
		dataType.LogicType = thriftapi.LogicType_SmallInt
		physicalType.NumberType = &thriftapi.NumberType{}
	case "BIGINT":
		dataType.LogicType = thriftapi.LogicType_BigInt
		physicalType.NumberType = &thriftapi.NumberType{}
	case "FLOAT":
		dataType.LogicType = thriftapi.LogicType_Float
		physicalType.NumberType = &thriftapi.NumberType{}
	case "DOUBLE":
		dataType.LogicType = thriftapi.LogicType_Double
		physicalType.NumberType = &thriftapi.NumberType{}
	case "VARCHAR", "TEXT", "STRING":
		dataType.LogicType = thriftapi.LogicType_Varchar
		physicalType.VarcharType = &thriftapi.VarcharType{}
	case "BOOL", "BOOLEAN":
		dataType.LogicType = thriftapi.LogicType_Boolean
		physicalType.NumberType = &thriftapi.NumberType{}
	case "DATE":
		dataType.LogicType = thriftapi.LogicType_Date
		physicalType.NumberType = &thriftapi.NumberType{}
	case "TIME":
		dataType.LogicType = thriftapi.LogicType_Time
		physicalType.NumberType = &thriftapi.NumberType{}
	case "DATETIME":
		dataType.LogicType = thriftapi.LogicType_DateTime
		physicalType.NumberType = &thriftapi.NumberType{}
	case "TIMESTAMP":
		dataType.LogicType = thriftapi.LogicType_Timestamp
		physicalType.NumberType = &thriftapi.NumberType{}
	case "JSON":
		dataType.LogicType = thriftapi.LogicType_Json
		physicalType.NumberType = &thriftapi.NumberType{}
	default:
		dataType.LogicType = thriftapi.LogicType_Varchar
		physicalType.VarcharType = &thriftapi.VarcharType{}
	}

	dataType.PhysicalType = physicalType
	return dataType
}

// convertToThriftParsedExpr converts an Expression to a thrift ParsedExpr
func convertToThriftParsedExpr(expr *Expression) (*thriftapi.ParsedExpr, error) {
	if expr == nil {
		return nil, nil
	}
	exprType, err := convertThriftExprType(expr)
	if err != nil {
		return nil, err
	}
	return &thriftapi.ParsedExpr{
		Type:      exprType,
		AliasName: expr.Alias,
	}, nil
}

func convertThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	switch expr.Type {
	case ExprTypeColumn, ExprTypeStar, ExprTypeConstant:
		return simpleThriftExprType(expr), nil
	case ExprTypeFunction:
		return functionThriftExprType(expr)
	case ExprTypeBinary, ExprTypeUnary, ExprTypeCast:
		return operandThriftExprType(expr)
	case ExprTypeIn, ExprTypeBetween, ExprTypeIsNull, ExprTypeLike, ExprTypeNotLike:
		return predicateThriftExprType(expr)
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), fmt.Sprintf("Unknown expression type: %v", expr.Type))
	}
}

func simpleThriftExprType(expr *Expression) *thriftapi.ParsedExprType {
	exprType := &thriftapi.ParsedExprType{}
	switch expr.Type {
	case ExprTypeColumn:
		exprType.ColumnExpr = &thriftapi.ColumnExpr{
			ColumnName: expr.ColumnName,
			Star:       false,
		}
	case ExprTypeStar:
		exprType.ColumnExpr = &thriftapi.ColumnExpr{
			ColumnName: []string{},
			Star:       true,
		}
	case ExprTypeConstant:
		if expr.Constant != nil {
			exprType.ConstantExpr = expr.Constant
		}
	}
	return exprType
}

func functionThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	funcExpr := &thriftapi.FunctionExpr{
		FunctionName: expr.FunctionName,
	}
	for _, arg := range expr.Arguments {
		thriftArg, err := convertToThriftParsedExpr(arg)
		if err != nil {
			return nil, err
		}
		// Handle DISTINCT modifier by wrapping the argument
		if arg.Distinct {
			// Wrap in a "distinct" function call
			thriftArg = &thriftapi.ParsedExpr{
				Type: &thriftapi.ParsedExprType{
					FunctionExpr: &thriftapi.FunctionExpr{
						FunctionName: "distinct",
						Arguments:    []*thriftapi.ParsedExpr{thriftArg},
					},
				},
			}
		}
		funcExpr.Arguments = append(funcExpr.Arguments, thriftArg)
	}
	return &thriftapi.ParsedExprType{FunctionExpr: funcExpr}, nil
}

func operandThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	switch expr.Type {
	case ExprTypeBinary:
		return binaryThriftExprType(expr)
	case ExprTypeUnary:
		return unaryThriftExprType(expr)
	default:
		return castThriftExprType(expr)
	}
}

func binaryThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	funcExpr := &thriftapi.FunctionExpr{
		FunctionName: mapBinaryOperator(expr.Operator),
	}
	leftArg, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	rightArg, err := convertToThriftParsedExpr(expr.Right)
	if err != nil {
		return nil, err
	}
	funcExpr.Arguments = []*thriftapi.ParsedExpr{leftArg, rightArg}
	return &thriftapi.ParsedExprType{FunctionExpr: funcExpr}, nil
}

func unaryThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	funcExpr := &thriftapi.FunctionExpr{
		FunctionName: expr.Operator,
	}
	arg, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	funcExpr.Arguments = []*thriftapi.ParsedExpr{arg}
	return &thriftapi.ParsedExprType{FunctionExpr: funcExpr}, nil
}

func castThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	castExpr := &thriftapi.CastExpr{
		DataType: expr.CastType,
	}
	innerExpr, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	castExpr.Expr = innerExpr
	return &thriftapi.ParsedExprType{CastExpr: castExpr}, nil
}

func predicateThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	switch expr.Type {
	case ExprTypeIn:
		return inThriftExprType(expr)
	case ExprTypeBetween:
		return betweenThriftExprType(expr)
	case ExprTypeIsNull:
		return isNullThriftExprType(expr)
	default:
		return likeThriftExprType(expr)
	}
}

func inThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	inExpr := &thriftapi.InExpr{
		InType: expr.InType,
	}
	leftOperand, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	inExpr.LeftOperand = leftOperand
	for _, val := range expr.InValues {
		thriftVal, err := convertToThriftParsedExpr(val)
		if err != nil {
			return nil, err
		}
		inExpr.Arguments = append(inExpr.Arguments, thriftVal)
	}
	return &thriftapi.ParsedExprType{InExpr: inExpr}, nil
}

func betweenThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	// BETWEEN is represented as a function: between(value, lower, upper)
	funcExpr := &thriftapi.FunctionExpr{
		FunctionName: "between",
	}
	valueArg, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	funcExpr.Arguments = append(funcExpr.Arguments, valueArg)
	for _, arg := range expr.Arguments {
		thriftArg, err := convertToThriftParsedExpr(arg)
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = append(funcExpr.Arguments, thriftArg)
	}
	return &thriftapi.ParsedExprType{FunctionExpr: funcExpr}, nil
}

func isNullThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	// `col IS NULL` is `is_null(col)` on the server, and `IS NOT NULL` is
	// `is_not_null(col)` - the same two functions the Python SDK emits.
	name := "is_not_null"
	if expr.InType {
		name = "is_null"
	}
	arg, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	return &thriftapi.ParsedExprType{FunctionExpr: &thriftapi.FunctionExpr{
		FunctionName: name,
		Arguments:    []*thriftapi.ParsedExpr{arg},
	}}, nil
}

func likeThriftExprType(expr *Expression) (*thriftapi.ParsedExprType, error) {
	name := "like"
	if expr.Type == ExprTypeNotLike {
		name = "not_like"
	}
	funcExpr, err := likeFunctionExpr(expr, name)
	if err != nil {
		return nil, err
	}
	return &thriftapi.ParsedExprType{FunctionExpr: funcExpr}, nil
}

func likeFunctionExpr(expr *Expression, name string) (*thriftapi.FunctionExpr, error) {
	funcExpr := &thriftapi.FunctionExpr{FunctionName: name}
	leftArg, err := convertToThriftParsedExpr(expr.Left)
	if err != nil {
		return nil, err
	}
	funcExpr.Arguments = append(funcExpr.Arguments, leftArg)
	patternArg, err := convertToThriftParsedExpr(expr.Arguments[0])
	if err != nil {
		return nil, err
	}
	funcExpr.Arguments = append(funcExpr.Arguments, patternArg)
	escapeConst := &thriftapi.ConstantExpr{
		LiteralType: thriftapi.LiteralType_String,
		StrValue:    stringPtr("\\"),
	}
	escapeArg := &thriftapi.ParsedExpr{
		Type: &thriftapi.ParsedExprType{ConstantExpr: escapeConst},
	}
	funcExpr.Arguments = append(funcExpr.Arguments, escapeArg)
	return funcExpr, nil
}

// mapBinaryOperator maps SQL operators to function names
func mapBinaryOperator(op string) string {
	switch op {
	case "=", "==":
		return "="
	case "!=", "<>":
		return "!="
	case ">":
		return ">"
	case "<":
		return "<"
	case ">=":
		return ">="
	case "<=":
		return "<="
	case "AND", "and":
		return "and"
	case "OR", "or":
		return "or"
	case "+":
		return "+"
	case "-":
		return "-"
	case "*":
		return "*"
	case "/":
		return "/"
	case "%":
		return "%"
	default:
		return op
	}
}

// ParseFilter parses a filter condition string
func ParseFilter(filter string) (*thriftapi.ParsedExpr, error) {
	if filter == "" {
		return nil, nil
	}
	return ParseExpr(filter)
}

// ParsedExprToString converts a ParsedExpr back to a string representation
func ParsedExprToString(expr *thriftapi.ParsedExpr) string {
	if expr == nil {
		return ""
	}

	result := parsedExprTypeToString(expr.Type)

	// Append alias if present
	if expr.AliasName != "" {
		result = fmt.Sprintf("%s as %s", result, expr.AliasName)
	}

	return result
}

func parsedExprTypeToString(exprType *thriftapi.ParsedExprType) string {
	switch {
	case exprType.ConstantExpr != nil:
		return constantExprToString(exprType.ConstantExpr)
	case exprType.ColumnExpr != nil:
		return columnExprToString(exprType.ColumnExpr)
	case exprType.FunctionExpr != nil:
		return functionExprToString(exprType.FunctionExpr)
	case exprType.CastExpr != nil:
		return castExprToString(exprType.CastExpr)
	case exprType.InExpr != nil:
		return inExprToString(exprType.InExpr)
	}
	return ""
}

func columnExprToString(columnExpr *thriftapi.ColumnExpr) string {
	if columnExpr.Star {
		return "*"
	}
	return strings.Join(columnExpr.ColumnName, ".")
}

func functionExprToString(functionExpr *thriftapi.FunctionExpr) string {
	funcName := functionExpr.FunctionName
	args := []string{}
	for _, arg := range functionExpr.Arguments {
		args = append(args, ParsedExprToString(arg))
	}
	// Special handling for "distinct" function - output as "distinct arg" not "distinct(arg)"
	if funcName == "distinct" && len(args) == 1 {
		return fmt.Sprintf("distinct %s", args[0])
	}
	if funcName == "case" {
		// Special handling for CASE WHEN expression
		// Arguments: [when(condition, result), when(condition, result), ..., else(value)]
		result := "case"
		for _, arg := range functionExpr.Arguments {
			if arg.Type != nil && arg.Type.FunctionExpr != nil {
				subFuncName := arg.Type.FunctionExpr.FunctionName
				subArgs := arg.Type.FunctionExpr.Arguments
				if subFuncName == "when" && len(subArgs) >= 2 {
					cond := ParsedExprToString(subArgs[0])
					res := ParsedExprToString(subArgs[1])
					result += fmt.Sprintf(" when %s then %s", cond, res)
				} else if subFuncName == "else" && len(subArgs) >= 1 {
					result += fmt.Sprintf(" else %s", ParsedExprToString(subArgs[0]))
				}
			}
		}
		return result + " end"
	}
	return fmt.Sprintf("%s(%s)", funcName, strings.Join(args, ", "))
}

func castExprToString(castExpr *thriftapi.CastExpr) string {
	inner := ParsedExprToString(castExpr.Expr)
	typeName := logicTypeToString(castExpr.DataType.LogicType)
	return fmt.Sprintf("CAST(%s AS %s)", inner, typeName)
}

func inExprToString(inExpr *thriftapi.InExpr) string {
	left := ParsedExprToString(inExpr.LeftOperand)
	values := []string{}
	for _, arg := range inExpr.Arguments {
		values = append(values, ParsedExprToString(arg))
	}
	if inExpr.InType {
		return fmt.Sprintf("%s IN (%s)", left, strings.Join(values, ", "))
	}
	return fmt.Sprintf("%s NOT IN (%s)", left, strings.Join(values, ", "))
}

// constantExprToString converts a ConstantExpr to string
func constantExprToString(expr *thriftapi.ConstantExpr) string {
	if expr == nil {
		return ""
	}

	switch expr.LiteralType {
	case thriftapi.LiteralType_Boolean:
		if expr.BoolValue != nil {
			return fmt.Sprintf("%v", *expr.BoolValue)
		}
	case thriftapi.LiteralType_Int64:
		if expr.I64Value != nil {
			return fmt.Sprintf("%d", *expr.I64Value)
		}
	case thriftapi.LiteralType_Double:
		if expr.F64Value != nil {
			return fmt.Sprintf("%f", *expr.F64Value)
		}
	case thriftapi.LiteralType_String:
		if expr.StrValue != nil {
			return QuoteStringLiteral(*expr.StrValue)
		}
	case thriftapi.LiteralType_Null:
		return "NULL"
	}

	return ""
}

// logicTypeToString converts a LogicType to string
func logicTypeToString(logicType thriftapi.LogicType) string {
	switch logicType {
	case thriftapi.LogicType_Integer:
		return "INTEGER"
	case thriftapi.LogicType_TinyInt:
		return "TINYINT"
	case thriftapi.LogicType_SmallInt:
		return "SMALLINT"
	case thriftapi.LogicType_BigInt:
		return "BIGINT"
	case thriftapi.LogicType_Float:
		return "FLOAT"
	case thriftapi.LogicType_Double:
		return "DOUBLE"
	case thriftapi.LogicType_Varchar:
		return "VARCHAR"
	case thriftapi.LogicType_Boolean:
		return "BOOLEAN"
	case thriftapi.LogicType_Date:
		return "DATE"
	case thriftapi.LogicType_Time:
		return "TIME"
	case thriftapi.LogicType_DateTime:
		return "DATETIME"
	case thriftapi.LogicType_Timestamp:
		return "TIMESTAMP"
	case thriftapi.LogicType_Json:
		return "JSON"
	default:
		return "UNKNOWN"
	}
}

type scalarTypeSpec struct {
	logicType thriftapi.LogicType
	varchar   bool
}

var scalarTypeSpecs = map[string]scalarTypeSpec{
	"bool":      {thriftapi.LogicType_Boolean, false},
	"boolean":   {thriftapi.LogicType_Boolean, false},
	"tinyint":   {thriftapi.LogicType_TinyInt, false},
	"int8":      {thriftapi.LogicType_TinyInt, false},
	"smallint":  {thriftapi.LogicType_SmallInt, false},
	"int16":     {thriftapi.LogicType_SmallInt, false},
	"int":       {thriftapi.LogicType_Integer, false},
	"integer":   {thriftapi.LogicType_Integer, false},
	"int32":     {thriftapi.LogicType_Integer, false},
	"bigint":    {thriftapi.LogicType_BigInt, false},
	"int64":     {thriftapi.LogicType_BigInt, false},
	"hugeint":   {thriftapi.LogicType_HugeInt, false},
	"int128":    {thriftapi.LogicType_HugeInt, false},
	"float":     {thriftapi.LogicType_Float, false},
	"float32":   {thriftapi.LogicType_Float, false},
	"double":    {thriftapi.LogicType_Double, false},
	"float64":   {thriftapi.LogicType_Double, false},
	"float16":   {thriftapi.LogicType_Float16, false},
	"bfloat16":  {thriftapi.LogicType_BFloat16, false},
	"varchar":   {thriftapi.LogicType_Varchar, true},
	"string":    {thriftapi.LogicType_Varchar, true},
	"json":      {thriftapi.LogicType_Json, false},
	"date":      {thriftapi.LogicType_Date, false},
	"time":      {thriftapi.LogicType_Time, false},
	"datetime":  {thriftapi.LogicType_DateTime, false},
	"timestamp": {thriftapi.LogicType_Timestamp, false},
	"interval":  {thriftapi.LogicType_Interval, false},
}

// parseDataType parses a string data type into thrift DataType
func parseDataType(typeStr string) (*thriftapi.DataType, error) {
	typeStr = strings.ToLower(strings.TrimSpace(typeStr))
	if typeStr == "" {
		return nil, fmt.Errorf("empty data type")
	}

	// Split by comma for complex types like "vector,1024,float32"
	parts := splitAndTrim(typeStr, ",")
	if len(parts) == 0 {
		return nil, fmt.Errorf("empty data type")
	}

	baseType := parts[0]

	switch baseType {
	case "vector", "multivector", "tensor", "tensorarray":
		// Embedding types: vector,dimension,element_type
		if len(parts) < 3 {
			return nil, fmt.Errorf("invalid %s type format, expected: %s,dimension,element_type", baseType, baseType)
		}
		return parseEmbeddingType(baseType, parts[1], parts[2])
	case "sparse":
		// Sparse type: sparse,dimension,value_type,index_type
		if len(parts) < 4 {
			return nil, fmt.Errorf("invalid sparse type format, expected: sparse,dimension,value_type,index_type")
		}
		return parseSparseType(parts[1], parts[2], parts[3])
	case "array":
		// Array type: array,element_type
		if len(parts) < 2 {
			return nil, fmt.Errorf("invalid array type format, expected: array,element_type")
		}
		dt := thriftapi.NewDataType()
		pt := thriftapi.NewPhysicalType()
		dt.LogicType = thriftapi.LogicType_Array
		pt.ArrayType = &thriftapi.ArrayType{}
		elementType, err := parseDataType(strings.Join(parts[1:], ","))
		if err != nil {
			return nil, fmt.Errorf("invalid array element type: %v", err)
		}
		pt.ArrayType.ElementDataType = elementType
		dt.PhysicalType = pt
		return dt, nil
	}

	spec, ok := scalarTypeSpecs[baseType]
	if !ok {
		return nil, fmt.Errorf("unsupported data type: %s", baseType)
	}
	dt := thriftapi.NewDataType()
	pt := thriftapi.NewPhysicalType()
	dt.LogicType = spec.logicType
	if spec.varchar {
		pt.VarcharType = &thriftapi.VarcharType{}
	} else {
		pt.NumberType = &thriftapi.NumberType{}
	}
	dt.PhysicalType = pt
	return dt, nil
}

// splitAndTrim splits a string by separator and trims spaces from each part
func splitAndTrim(s, sep string) []string {
	parts := strings.Split(s, sep)
	result := make([]string, 0, len(parts))
	for _, p := range parts {
		p = strings.TrimSpace(p)
		if p != "" {
			result = append(result, p)
		}
	}
	return result
}

// parseEmbeddingType parses embedding types (vector, multivector, tensor, tensorarray)
func parseEmbeddingType(baseType, dimensionStr, elementTypeStr string) (*thriftapi.DataType, error) {
	dt := thriftapi.NewDataType()
	pt := thriftapi.NewPhysicalType()

	switch baseType {
	case "vector":
		dt.LogicType = thriftapi.LogicType_Embedding
	case "multivector":
		dt.LogicType = thriftapi.LogicType_MultiVector
	case "tensor":
		dt.LogicType = thriftapi.LogicType_Tensor
	case "tensorarray":
		dt.LogicType = thriftapi.LogicType_TensorArray
	}

	dimension, err := strconv.ParseInt(dimensionStr, 10, 32)
	if err != nil {
		return nil, fmt.Errorf("invalid dimension: %s", dimensionStr)
	}

	elementType, err := parseElementType(elementTypeStr)
	if err != nil {
		return nil, err
	}

	embeddingType := &thriftapi.EmbeddingType{
		Dimension:   int32(dimension),
		ElementType: elementType,
	}
	pt.EmbeddingType = embeddingType
	dt.PhysicalType = pt
	return dt, nil
}

// parseSparseType parses sparse type
func parseSparseType(dimensionStr, valueTypeStr, indexTypeStr string) (*thriftapi.DataType, error) {
	dt := thriftapi.NewDataType()
	pt := thriftapi.NewPhysicalType()
	dt.LogicType = thriftapi.LogicType_Sparse

	dimension, err := strconv.ParseInt(dimensionStr, 10, 64)
	if err != nil {
		return nil, fmt.Errorf("invalid dimension: %s", dimensionStr)
	}

	elementType, err := parseElementType(valueTypeStr)
	if err != nil {
		return nil, err
	}

	idxType, err := parseElementType(indexTypeStr)
	if err != nil {
		return nil, err
	}

	sparseType := &thriftapi.SparseType{
		Dimension:   dimension,
		ElementType: elementType,
		IndexType:   idxType,
	}
	pt.SparseType = sparseType
	dt.PhysicalType = pt
	return dt, nil
}

// parseElementType parses element type string to ElementType
func parseElementType(typeStr string) (thriftapi.ElementType, error) {
	switch typeStr {
	case "bit":
		return thriftapi.ElementType_ElementBit, nil
	case "float32", "float", "f32":
		return thriftapi.ElementType_ElementFloat32, nil
	case "float64", "double", "f64":
		return thriftapi.ElementType_ElementFloat64, nil
	case "float16", "f16":
		return thriftapi.ElementType_ElementFloat16, nil
	case "bfloat16", "bf16":
		return thriftapi.ElementType_ElementBFloat16, nil
	case "uint8", "u8":
		return thriftapi.ElementType_ElementUInt8, nil
	case "int8", "i8":
		return thriftapi.ElementType_ElementInt8, nil
	case "int16", "i16":
		return thriftapi.ElementType_ElementInt16, nil
	case "int32", "int", "i32":
		return thriftapi.ElementType_ElementInt32, nil
	case "int64", "i64":
		return thriftapi.ElementType_ElementInt64, nil
	default:
		return thriftapi.ElementType_ElementBit, fmt.Errorf("unsupported element type: %s", typeStr)
	}
}

func fillSparseConstant(expr *thriftapi.ConstantExpr, indices []int, values []float64) {
	expr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
	expr.I64ArrayIdx = make([]int64, len(indices))
	expr.F64ArrayValue = make([]float64, len(values))
	for i, idx := range indices {
		expr.I64ArrayIdx[i] = int64(idx)
	}
	for i, val := range values {
		expr.F64ArrayValue[i] = val
	}
}

func arrayConstantValues(elements []interface{}) ([]*thriftapi.ConstantExpr, error) {
	children := make([]*thriftapi.ConstantExpr, 0, len(elements))
	for _, elem := range elements {
		childExpr, err := ParseConstantValue(elem)
		if err != nil {
			return nil, err
		}
		children = append(children, childExpr)
	}
	return children, nil
}

// ParseConstantValue parses a default value into thrift ConstantExpr
func ParseConstantValue(value interface{}) (*thriftapi.ConstantExpr, error) {
	expr := thriftapi.NewConstantExpr()
	if handled, err := setScalarConstant(expr, value); handled {
		return expr, err
	}
	if handled, err := setCompositeConstant(expr, value); handled {
		return expr, err
	}
	// Use reflection for complex types
	rv := reflect.ValueOf(value)
	switch rv.Kind() {
	case reflect.Slice, reflect.Array:
		return parseSliceConstantValue(rv, expr)
	case reflect.Map:
		return parseMapConstantValue(rv, expr)
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Invalid constant type: %T", value))
	}
}

func setScalarConstant(expr *thriftapi.ConstantExpr, value interface{}) (bool, error) {
	switch v := value.(type) {
	case bool:
		expr.LiteralType = thriftapi.LiteralType_Boolean
		expr.BoolValue = &v
	case int:
		expr.LiteralType = thriftapi.LiteralType_Int64
		i64 := int64(v)
		expr.I64Value = &i64
	case int8:
		expr.LiteralType = thriftapi.LiteralType_Int64
		i64 := int64(v)
		expr.I64Value = &i64
	case int16:
		expr.LiteralType = thriftapi.LiteralType_Int64
		i64 := int64(v)
		expr.I64Value = &i64
	case int32:
		expr.LiteralType = thriftapi.LiteralType_Int64
		i64 := int64(v)
		expr.I64Value = &i64
	case int64:
		expr.LiteralType = thriftapi.LiteralType_Int64
		expr.I64Value = &v
	case float32:
		expr.LiteralType = thriftapi.LiteralType_Double
		f64 := float64(v)
		expr.F64Value = &f64
	case float64:
		expr.LiteralType = thriftapi.LiteralType_Double
		expr.F64Value = &v
	case string:
		expr.LiteralType = thriftapi.LiteralType_String
		expr.StrValue = &v
	case nil:
		expr.LiteralType = thriftapi.LiteralType_Null
	default:
		return false, nil
	}
	return true, nil
}

func setCompositeConstant(expr *thriftapi.ConstantExpr, value interface{}) (bool, error) {
	switch v := value.(type) {
	case SparseVector:
		fillSparseConstant(expr, v.Indices, v.Values)
	case *SparseVector:
		if v == nil {
			expr.LiteralType = thriftapi.LiteralType_Null
		} else {
			fillSparseConstant(expr, v.Indices, v.Values)
		}
	case Array:
		children, err := arrayConstantValues(v.Elements)
		if err != nil {
			return true, err
		}
		expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
		expr.CurlyBracketsArray = children
	case *Array:
		if v == nil {
			expr.LiteralType = thriftapi.LiteralType_Null
		} else {
			children, err := arrayConstantValues(v.Elements)
			if err != nil {
				return true, err
			}
			expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
			expr.CurlyBracketsArray = children
		}
	default:
		return false, nil
	}
	return true, nil
}

// parseSliceConstantValue handles slices and arrays for constant expressions
func parseSliceConstantValue(rv reflect.Value, expr *thriftapi.ConstantExpr) (*thriftapi.ConstantExpr, error) {
	if rv.Len() == 0 {
		expr.LiteralType = thriftapi.LiteralType_IntegerArray
		expr.I64ArrayValue = []int64{}
		return expr, nil
	}
	dim := 1
	elemType := rv.Type().Elem()
	for elemType.Kind() == reflect.Slice {
		dim++
		elemType = elemType.Elem()
	}
	switch elemType.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		if err := fillIntSliceConstant(expr, rv, dim); err != nil {
			return nil, err
		}
	case reflect.Float32, reflect.Float64:
		if err := fillFloatSliceConstant(expr, rv, dim); err != nil {
			return nil, err
		}
	case reflect.Interface:
		if err := fillInterfaceSliceConstant(expr, rv); err != nil {
			return nil, err
		}
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported slice element type: %v", elemType.Kind()))
	}
	return expr, nil
}

func fillIntSliceConstant(expr *thriftapi.ConstantExpr, rv reflect.Value, dim int) error {
	get := func(v reflect.Value) int64 { return v.Int() }
	switch dim {
	case 1:
		expr.LiteralType = thriftapi.LiteralType_IntegerArray
		expr.I64ArrayValue = values1D(rv, get)
	case 2:
		values, err := values2D(rv, get)
		if err != nil {
			return err
		}
		expr.LiteralType = thriftapi.LiteralType_IntegerTensor
		expr.I64TensorValue = values
	case 3:
		values, err := values3D(rv, get)
		if err != nil {
			return err
		}
		expr.LiteralType = thriftapi.LiteralType_IntegerTensorArray
		expr.I64TensorArrayValue = values
	default:
		return unsupportedSliceDimError(dim)
	}
	return nil
}

func fillFloatSliceConstant(expr *thriftapi.ConstantExpr, rv reflect.Value, dim int) error {
	get := func(v reflect.Value) float64 { return v.Float() }
	switch dim {
	case 1:
		expr.LiteralType = thriftapi.LiteralType_DoubleArray
		expr.F64ArrayValue = values1D(rv, get)
	case 2:
		values, err := values2D(rv, get)
		if err != nil {
			return err
		}
		expr.LiteralType = thriftapi.LiteralType_DoubleTensor
		expr.F64TensorValue = values
	case 3:
		values, err := values3D(rv, get)
		if err != nil {
			return err
		}
		expr.LiteralType = thriftapi.LiteralType_DoubleTensorArray
		expr.F64TensorArrayValue = values
	default:
		return unsupportedSliceDimError(dim)
	}
	return nil
}

func values1D[T any](rv reflect.Value, get func(reflect.Value) T) []T {
	arr := make([]T, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		arr[i] = get(rv.Index(i))
	}
	return arr
}

func values2D[T any](rv reflect.Value, get func(reflect.Value) T) ([][]T, error) {
	tensor := make([][]T, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		inner := rv.Index(i)
		if inner.Kind() != reflect.Slice {
			return nil, invalidConstant("2D slice must contain slices")
		}
		tensor[i] = values1D(inner, get)
	}
	return tensor, nil
}

func values3D[T any](rv reflect.Value, get func(reflect.Value) T) ([][][]T, error) {
	tensorArray := make([][][]T, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		mid := rv.Index(i)
		if mid.Kind() != reflect.Slice {
			return nil, invalidConstant("3D slice must contain slices")
		}
		tensorArray[i] = make([][]T, mid.Len())
		for j := 0; j < mid.Len(); j++ {
			inner := mid.Index(j)
			if inner.Kind() != reflect.Slice {
				return nil, invalidConstant("3D slice must contain slices of slices")
			}
			tensorArray[i][j] = values1D(inner, get)
		}
	}
	return tensorArray, nil
}

func invalidConstant(msg string) error {
	return NewInfinityException(int(ErrorCodeInvalidConstantType), msg)
}

func unsupportedSliceDimError(dim int) error {
	return invalidConstant(fmt.Sprintf("Unsupported slice dimension: %d", dim))
}

func fillInterfaceSliceConstant(expr *thriftapi.ConstantExpr, rv reflect.Value) error {
	allFloat, allInt, anyFloat := classifyInterfaceSlice(rv)
	if allInt && anyFloat {
		allInt = false
		allFloat = true
	}
	if allFloat && rv.Len() > 0 {
		expr.LiteralType = thriftapi.LiteralType_DoubleArray
		expr.F64ArrayValue = interfaceFloatArray(rv)
	} else if allInt && rv.Len() > 0 {
		expr.LiteralType = thriftapi.LiteralType_IntegerArray
		expr.I64ArrayValue = interfaceIntArray(rv)
	} else {
		children, err := arrayConstantValues(reflectSliceInterfaces(rv))
		if err != nil {
			return err
		}
		expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
		expr.CurlyBracketsArray = children
	}
	return nil
}

func classifyInterfaceSlice(rv reflect.Value) (allFloat, allInt, anyFloat bool) {
	allFloat, allInt = true, true
	for i := 0; i < rv.Len(); i++ {
		switch rv.Index(i).Interface().(type) {
		case float64, float32:
			anyFloat = true
		case int, int8, int16, int32, int64:
			allFloat = false
		case nil:
		default:
			allFloat = false
			allInt = false
		}
		if !allFloat && !allInt {
			break
		}
	}
	return allFloat, allInt, anyFloat
}

func interfaceFloatArray(rv reflect.Value) []float64 {
	arr := make([]float64, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		switch v := rv.Index(i).Interface().(type) {
		case float64:
			arr[i] = v
		case float32:
			arr[i] = float64(v)
		case int:
			arr[i] = float64(v)
		case int8:
			arr[i] = float64(v)
		case int16:
			arr[i] = float64(v)
		case int32:
			arr[i] = float64(v)
		case int64:
			arr[i] = float64(v)
		}
	}
	return arr
}

func interfaceIntArray(rv reflect.Value) []int64 {
	arr := make([]int64, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		switch v := rv.Index(i).Interface().(type) {
		case int:
			arr[i] = int64(v)
		case int8:
			arr[i] = int64(v)
		case int16:
			arr[i] = int64(v)
		case int32:
			arr[i] = int64(v)
		case int64:
			arr[i] = v
		}
	}
	return arr
}

func reflectSliceInterfaces(rv reflect.Value) []interface{} {
	values := make([]interface{}, rv.Len())
	for i := 0; i < rv.Len(); i++ {
		values[i] = rv.Index(i).Interface()
	}
	return values
}

// parseMapConstantValue handles maps for sparse array constant expressions
func parseMapConstantValue(rv reflect.Value, expr *thriftapi.ConstantExpr) (*thriftapi.ConstantExpr, error) {
	if rv.Len() == 0 {
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "Empty sparse vector")
	}

	// Check key type - must be integer
	if rv.Type().Key().Kind() != reflect.Int && rv.Type().Key().Kind() != reflect.Int64 {
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "Sparse vector keys must be integers")
	}

	// Determine value type
	valueType := rv.Type().Elem()
	switch valueType.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		// Sparse integer array
		expr.LiteralType = thriftapi.LiteralType_SparseIntegerArray
		indices, values := mapIntKeys(rv, reflect.Value.Int)
		expr.I64ArrayIdx = indices
		expr.I64ArrayValue = values
	case reflect.Float32, reflect.Float64:
		// Sparse double array
		expr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
		indices, values := mapIntKeys(rv, reflect.Value.Float)
		expr.I64ArrayIdx = indices
		expr.F64ArrayValue = values
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported sparse vector value type: %v", valueType.Kind()))
	}

	return expr, nil
}

func mapIntKeys[T int64 | float64](rv reflect.Value, convert func(reflect.Value) T) ([]int64, []T) {
	indices := make([]int64, 0, rv.Len())
	values := make([]T, 0, rv.Len())
	iter := rv.MapRange()
	for iter.Next() {
		indices = append(indices, iter.Key().Int())
		values = append(values, convert(iter.Value()))
	}
	return indices, values
}
