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

	// Check for star
	if expr == "*" {
		return &Expression{Type: ExprTypeStar, IsStar: true}, nil
	}

	// Check for CAST expression - only if it's the complete expression (not part of comparison)
	// We check this by verifying the CAST ends properly and is not followed by operators
	if strings.HasPrefix(strings.ToUpper(expr), "CAST(") && isCompleteCastExpression(expr) {
		return parseCastExpression(expr)
	}

	// Check for CASE WHEN expression
	if strings.HasPrefix(strings.ToUpper(expr), "CASE ") {
		return parseCaseWhenExpression(expr)
	}

	// Check for parentheses - only remove if the entire expression is wrapped
	// and parentheses are balanced
	if strings.HasPrefix(expr, "(") && strings.HasSuffix(expr, ")") {
		// Check if the outer parentheses are matched (not just prefix/suffix)
		if isBalancedParentheses(expr) && isOuterParentheses(expr) {
			// Remove outer parentheses and parse inner
			return parseExpressionInternal(expr[1 : len(expr)-1])
		}
	}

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
			}, nil
		}
	}

	// Check for unary NOT with ! operator
	if strings.HasPrefix(expr, "!") {
		inner, err := parseExpressionInternal(expr[1:])
		if err != nil {
			return nil, err
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "not",
			Left:     inner,
		}, nil
	}

	// Check for unary NOT keyword (must be before comparison operators: the
	// operand of NOT is a comparison, e.g. "NOT a = 1")
	if strings.HasPrefix(strings.ToUpper(expr), "NOT ") {
		inner, err := parseExpressionInternal(expr[4:])
		if err != nil {
			return nil, err
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "not",
			Left:     inner,
		}, nil
	}

	// Check for comparison operators
	for _, op := range []string{">=", "<=", "!=", "<>", ">", "<", "="} {
		if left, right, found := splitByOperator(expr, op); found {
			return &Expression{
				Type:     ExprTypeBinary,
				Operator: op,
				Left:     left,
				Right:    right,
			}, nil
		}
	}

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
			}, nil
		}
	}

	// Check for IN expression (after binary operators to allow AND/OR to work)
	if inExpr := parseInExpression(expr); inExpr != nil {
		return inExpr, nil
	}

	// Check for BETWEEN expression (after binary operators to allow AND to work)
	if betweenExpr := parseBetweenExpression(expr); betweenExpr != nil {
		return betweenExpr, nil
	}

	// Check for IS NULL / IS NOT NULL. The predicate is a function of one
	// column on the server (`is_null` / `is_not_null`), exactly as the Python
	// SDK encodes it.
	if isExpr := parseIsNullExpression(expr); isExpr != nil {
		return isExpr, nil
	}

	// Check for LIKE / NOT LIKE expression (after binary operators to allow AND to work)
	if likeExpr := parseLikeExpression(expr); likeExpr != nil {
		return likeExpr, nil
	}

	// Check for unary minus
	if strings.HasPrefix(expr, "-") {
		inner, err := parseExpressionInternal(expr[1:])
		if err != nil {
			return nil, err
		}
		return &Expression{
			Type:     ExprTypeUnary,
			Operator: "-",
			Left:     inner,
		}, nil
	}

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

	// Find AS keyword
	asIdx := strings.Index(strings.ToUpper(expr), " AS ")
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

	// Split by WHEN and ELSE keywords
	remaining := inner
	for {
		remaining = strings.TrimSpace(remaining)
		remainingUpper := strings.ToUpper(remaining)

		// Find the next WHEN or ELSE
		whenIdx := strings.Index(remainingUpper, "WHEN ")
		elseIdx := strings.Index(remainingUpper, "ELSE ")

		// Determine which comes first
		nextIdx := -1
		nextType := ""
		if whenIdx != -1 && (elseIdx == -1 || whenIdx < elseIdx) {
			nextIdx = whenIdx
			nextType = "WHEN"
		} else if elseIdx != -1 {
			nextIdx = elseIdx
			nextType = "ELSE"
		}

		if nextIdx == -1 {
			break
		}

		if nextType == "WHEN" {
			// Parse WHEN clause
			whenContent := strings.TrimSpace(remaining[nextIdx+5:])
			// Find THEN
			thenIdx := strings.Index(strings.ToUpper(whenContent), " THEN ")
			if thenIdx == -1 {
				return nil, NewInfinityException(int(ErrorCodeInvalidExpression), "Invalid CASE WHEN: missing THEN")
			}

			condition := strings.TrimSpace(whenContent[:thenIdx])
			remaining = strings.TrimSpace(whenContent[thenIdx+6:])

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
				return nil, err
			}
			parsedResult, err := parseExpressionInternal(result)
			if err != nil {
				return nil, err
			}

			// Store as a "when" function with condition and result
			whenClause := &Expression{
				Type:         ExprTypeFunction,
				FunctionName: "when",
				Arguments:    []*Expression{parsedCondition, parsedResult},
			}
			args = append(args, whenClause)
		} else if nextType == "ELSE" {
			// Parse ELSE clause
			elseContent := strings.TrimSpace(remaining[nextIdx+5:])
			elseExpr, err := parseExpressionInternal(elseContent)
			if err != nil {
				return nil, err
			}
			// Store as an "else" function
			elseClause := &Expression{
				Type:         ExprTypeFunction,
				FunctionName: "else",
				Arguments:    []*Expression{elseExpr},
			}
			args = append(args, elseClause)
			break
		}
	}

	return &Expression{
		Type:         ExprTypeFunction,
		FunctionName: "case",
		Arguments:    args,
	}, nil
}

// parseInExpression parses an IN or NOT IN expression
func parseInExpression(expr string) *Expression {
	exprUpper := strings.ToUpper(expr)

	// Check for NOT IN
	notInIdx := strings.Index(exprUpper, " NOT IN ")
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
	inIdx := strings.Index(exprUpper, " IN ")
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
	exprUpper := strings.ToUpper(expr)

	betweenIdx := strings.Index(exprUpper, " BETWEEN ")
	andIdx := strings.LastIndex(exprUpper, " AND ")

	if betweenIdx != -1 && andIdx != -1 && andIdx > betweenIdx {
		valueExpr := strings.TrimSpace(expr[:betweenIdx])
		lowerExpr := strings.TrimSpace(expr[betweenIdx+9 : andIdx])
		upperExpr := strings.TrimSpace(expr[andIdx+5:])

		value, err1 := parseExpressionInternal(valueExpr)
		lower, err2 := parseExpressionInternal(lowerExpr)
		upper, err3 := parseExpressionInternal(upperExpr)

		if err1 == nil && err2 == nil && err3 == nil {
			return &Expression{
				Type:      ExprTypeBetween,
				Left:      value,
				Arguments: []*Expression{lower, upper},
			}
		}
	}

	return nil
}

// parseLikeExpression parses a LIKE or NOT LIKE expression
func parseLikeExpression(expr string) *Expression {
	exprUpper := strings.ToUpper(expr)

	// Check for NOT LIKE first (must come before LIKE)
	notLikeIdx := findTopLevelOperator(exprUpper, " NOT LIKE ")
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
	likeIdx := findTopLevelOperator(exprUpper, " LIKE ")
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
		if !inSingle && !inDouble && parenCount == 0 && strings.EqualFold(expr[i:i+len(op)], op) {
			return i
		}
	}
	return -1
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

		if !inQuote && (c == '\'' || c == '"') {
			inQuote = true
			quoteChar = rune(c)
			current.WriteByte(c)
		} else if inQuote && rune(c) == quoteChar {
			// Check if it's escaped
			if i > 0 && argsStr[i-1] == '\\' {
				current.WriteByte(c)
			} else {
				inQuote = false
				current.WriteByte(c)
			}
		} else if !inQuote && c == '(' {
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
			// Check if this is the operator
			if strings.EqualFold(expr[i:i+opLen], op) {
				// For word operators, make sure it's not part of a larger word
				// For example, AND should not match ANDROID
				if isWordOp {
					if i+opLen < len(expr) && isAlphaNum(expr[i+opLen]) {
						continue
					}
					if i > 0 && isAlphaNum(expr[i-1]) {
						continue
					}
				}

				leftExpr := strings.TrimSpace(expr[:i])
				rightExpr := strings.TrimSpace(expr[i+opLen:])

				left, err1 := parseExpressionInternal(leftExpr)
				right, err2 := parseExpressionInternal(rightExpr)

				if err1 == nil && err2 == nil {
					return left, right, true
				}
			}
		}
	}

	return nil, nil, false
}

// splitByLastOperator splits an expression at the rightmost top-level
// occurrence of any of the given single-character operators, respecting
// parentheses and string literals. Splitting at the rightmost operator makes
// operators of equal precedence left associative.
func splitByLastOperator(expr string, ops []string) (*Expression, *Expression, string, bool) {
	expr = strings.TrimSpace(expr)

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

	// Try the rightmost operator first. An operator that leaves an
	// unparsable side, such as the unary minus in "c1 - -5", is skipped.
	for j := len(positions) - 1; j >= 0; j-- {
		i := positions[j]
		left, err1 := parseExpressionInternal(strings.TrimSpace(expr[:i]))
		right, err2 := parseExpressionInternal(strings.TrimSpace(expr[i+1:]))
		if err1 == nil && err2 == nil {
			return left, right, string(expr[i]), true
		}
	}

	return nil, nil, "", false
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
		if !inString && (ch == '\'' || ch == '"') {
			inString = true
			stringQuote = ch
		} else if inString && ch == stringQuote {
			if i+1 < len(runes) && runes[i+1] == stringQuote {
				current += string(ch) + string(ch)
				i++
				continue
			}
			inString = false
			stringQuote = 0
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

// isAlphaNum checks if a character is alphanumeric
func isAlphaNum(ch byte) bool {
	return (ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || (ch >= '0' && ch <= '9') || ch == '_'
}

// isCompleteCastExpression checks if the expression is a complete CAST expression
// and not part of a larger expression like "CAST(c1 AS INTEGER) = 1"
func isCompleteCastExpression(expr string) bool {
	// Check if this CAST expression is followed by any binary operator
	// Find the matching closing parenthesis for CAST(
	if !strings.HasPrefix(strings.ToUpper(expr), "CAST(") {
		return false
	}

	// Find the position after the matching closing paren of CAST
	parenCount := 0
	castEnd := -1
	for i, ch := range expr {
		if ch == '(' {
			parenCount++
		} else if ch == ')' {
			parenCount--
			if parenCount == 0 {
				castEnd = i
				break
			}
		}
	}

	// If we didn't find a matching closing paren, it's not a complete CAST
	if castEnd == -1 {
		return false
	}

	// If there's more content after the CAST, check if it's an operator
	if castEnd < len(expr)-1 {
		remaining := strings.TrimSpace(expr[castEnd+1:])
		// If remaining starts with a comparison or arithmetic operator,
		// then this CAST is part of a larger expression
		if len(remaining) > 0 {
			// Check for operators: =, !=, <>, >, <, >=, <=, +, -, *, /, %
			operators := []string{"!=", "<>", ">=", "<=", "=", ">", "<", "+", "-", "*", "/", "%"}
			for _, op := range operators {
				if strings.HasPrefix(remaining, op) {
					return false
				}
			}
		}
	}

	return true
}

// isBalancedParentheses checks if all parentheses in the expression are balanced
func isBalancedParentheses(expr string) bool {
	count := 0
	for _, ch := range expr {
		if ch == '(' {
			count++
		} else if ch == ')' {
			count--
			if count < 0 {
				return false
			}
		}
	}
	return count == 0
}

// isOuterParentheses checks if the first and last parentheses are a matching pair
// that wraps the entire expression (not just prefix/suffix of sub-expressions)
func isOuterParentheses(expr string) bool {
	if !strings.HasPrefix(expr, "(") || !strings.HasSuffix(expr, ")") {
		return false
	}

	// Track parentheses depth - the outermost pair should close at the end
	depth := 0
	for i, ch := range expr {
		if ch == '(' {
			depth++
		} else if ch == ')' {
			depth--
			// If we close back to 0 before the end, the outer parens don't match
			if depth == 0 && i < len(expr)-1 {
				return false
			}
		}
	}
	return depth == 0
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

	parsedExpr := &thriftapi.ParsedExpr{}
	exprType := &thriftapi.ParsedExprType{}

	switch expr.Type {
	case ExprTypeColumn:
		columnExpr := &thriftapi.ColumnExpr{
			ColumnName: expr.ColumnName,
			Star:       false,
		}
		exprType.ColumnExpr = columnExpr

	case ExprTypeStar:
		columnExpr := &thriftapi.ColumnExpr{
			ColumnName: []string{},
			Star:       true,
		}
		exprType.ColumnExpr = columnExpr

	case ExprTypeConstant:
		if expr.Constant != nil {
			exprType.ConstantExpr = expr.Constant
		}

	case ExprTypeFunction:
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
		exprType.FunctionExpr = funcExpr

	case ExprTypeBinary:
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
		exprType.FunctionExpr = funcExpr

	case ExprTypeUnary:
		funcExpr := &thriftapi.FunctionExpr{
			FunctionName: expr.Operator,
		}
		arg, err := convertToThriftParsedExpr(expr.Left)
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = []*thriftapi.ParsedExpr{arg}
		exprType.FunctionExpr = funcExpr

	case ExprTypeCast:
		castExpr := &thriftapi.CastExpr{
			DataType: expr.CastType,
		}
		innerExpr, err := convertToThriftParsedExpr(expr.Left)
		if err != nil {
			return nil, err
		}
		castExpr.Expr = innerExpr
		exprType.CastExpr = castExpr

	case ExprTypeIn:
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
		exprType.InExpr = inExpr

	case ExprTypeBetween:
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
		exprType.FunctionExpr = funcExpr

	case ExprTypeIsNull:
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
		exprType.FunctionExpr = &thriftapi.FunctionExpr{
			FunctionName: name,
			Arguments:    []*thriftapi.ParsedExpr{arg},
		}

	case ExprTypeLike:
		// LIKE is represented as a function: like(column, pattern, escape)
		funcExpr := &thriftapi.FunctionExpr{
			FunctionName: "like",
		}
		// Left operand is the column
		leftArg, err := convertToThriftParsedExpr(expr.Left)
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = append(funcExpr.Arguments, leftArg)

		// Pattern is the first argument
		patternArg, err := convertToThriftParsedExpr(expr.Arguments[0])
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = append(funcExpr.Arguments, patternArg)

		// Default escape character is backslash
		escapeConst := &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_String,
			StrValue:    stringPtr("\\"),
		}
		escapeArg := &thriftapi.ParsedExpr{
			Type: &thriftapi.ParsedExprType{
				ConstantExpr: escapeConst,
			},
		}
		funcExpr.Arguments = append(funcExpr.Arguments, escapeArg)
		exprType.FunctionExpr = funcExpr

	case ExprTypeNotLike:
		// NOT LIKE is represented as a function: not_like(column, pattern, escape)
		funcExpr := &thriftapi.FunctionExpr{
			FunctionName: "not_like",
		}
		// Left operand is the column
		leftArg, err := convertToThriftParsedExpr(expr.Left)
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = append(funcExpr.Arguments, leftArg)

		// Pattern is the first argument
		patternArg, err := convertToThriftParsedExpr(expr.Arguments[0])
		if err != nil {
			return nil, err
		}
		funcExpr.Arguments = append(funcExpr.Arguments, patternArg)

		// Default escape character is backslash
		escapeConst := &thriftapi.ConstantExpr{
			LiteralType: thriftapi.LiteralType_String,
			StrValue:    stringPtr("\\"),
		}
		escapeArg := &thriftapi.ParsedExpr{
			Type: &thriftapi.ParsedExprType{
				ConstantExpr: escapeConst,
			},
		}
		funcExpr.Arguments = append(funcExpr.Arguments, escapeArg)
		exprType.FunctionExpr = funcExpr

	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidExpression), fmt.Sprintf("Unknown expression type: %v", expr.Type))
	}

	parsedExpr.Type = exprType
	parsedExpr.AliasName = expr.Alias
	return parsedExpr, nil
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

	exprType := expr.Type
	result := ""

	if exprType.ConstantExpr != nil {
		result = constantExprToString(exprType.ConstantExpr)
	} else if exprType.ColumnExpr != nil {
		if exprType.ColumnExpr.Star {
			result = "*"
		} else {
			result = strings.Join(exprType.ColumnExpr.ColumnName, ".")
		}
	} else if exprType.FunctionExpr != nil {
		funcName := exprType.FunctionExpr.FunctionName
		args := []string{}
		for _, arg := range exprType.FunctionExpr.Arguments {
			args = append(args, ParsedExprToString(arg))
		}
		// Special handling for "distinct" function - output as "distinct arg" not "distinct(arg)"
		if funcName == "distinct" && len(args) == 1 {
			result = fmt.Sprintf("distinct %s", args[0])
		} else if funcName == "case" {
			// Special handling for CASE WHEN expression
			// Arguments: [when(condition, result), when(condition, result), ..., else(value)]
			result = "case"
			for _, arg := range exprType.FunctionExpr.Arguments {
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
			result += " end"
		} else {
			result = fmt.Sprintf("%s(%s)", funcName, strings.Join(args, ", "))
		}
	} else if exprType.CastExpr != nil {
		inner := ParsedExprToString(exprType.CastExpr.Expr)
		typeName := logicTypeToString(exprType.CastExpr.DataType.LogicType)
		result = fmt.Sprintf("CAST(%s AS %s)", inner, typeName)
	} else if exprType.InExpr != nil {
		left := ParsedExprToString(exprType.InExpr.LeftOperand)
		values := []string{}
		for _, arg := range exprType.InExpr.Arguments {
			values = append(values, ParsedExprToString(arg))
		}
		if exprType.InExpr.InType {
			result = fmt.Sprintf("%s IN (%s)", left, strings.Join(values, ", "))
		} else {
			result = fmt.Sprintf("%s NOT IN (%s)", left, strings.Join(values, ", "))
		}
	}

	// Append alias if present
	if expr.AliasName != "" {
		result = fmt.Sprintf("%s as %s", result, expr.AliasName)
	}

	return result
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
			return fmt.Sprintf("'%s'", *expr.StrValue)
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

	dt := thriftapi.NewDataType()
	pt := thriftapi.NewPhysicalType()

	switch baseType {
	case "bool", "boolean":
		dt.LogicType = thriftapi.LogicType_Boolean
		pt.NumberType = &thriftapi.NumberType{}
	case "tinyint", "int8":
		dt.LogicType = thriftapi.LogicType_TinyInt
		pt.NumberType = &thriftapi.NumberType{}
	case "smallint", "int16":
		dt.LogicType = thriftapi.LogicType_SmallInt
		pt.NumberType = &thriftapi.NumberType{}
	case "int", "integer", "int32":
		dt.LogicType = thriftapi.LogicType_Integer
		pt.NumberType = &thriftapi.NumberType{}
	case "bigint", "int64":
		dt.LogicType = thriftapi.LogicType_BigInt
		pt.NumberType = &thriftapi.NumberType{}
	case "hugeint", "int128":
		dt.LogicType = thriftapi.LogicType_HugeInt
		pt.NumberType = &thriftapi.NumberType{}
	case "float", "float32":
		dt.LogicType = thriftapi.LogicType_Float
		pt.NumberType = &thriftapi.NumberType{}
	case "double", "float64":
		dt.LogicType = thriftapi.LogicType_Double
		pt.NumberType = &thriftapi.NumberType{}
	case "float16":
		dt.LogicType = thriftapi.LogicType_Float16
		pt.NumberType = &thriftapi.NumberType{}
	case "bfloat16":
		dt.LogicType = thriftapi.LogicType_BFloat16
		pt.NumberType = &thriftapi.NumberType{}
	case "varchar", "string":
		dt.LogicType = thriftapi.LogicType_Varchar
		pt.VarcharType = &thriftapi.VarcharType{}
	case "json":
		dt.LogicType = thriftapi.LogicType_Json
		pt.NumberType = &thriftapi.NumberType{}
	case "date":
		dt.LogicType = thriftapi.LogicType_Date
		pt.NumberType = &thriftapi.NumberType{}
	case "time":
		dt.LogicType = thriftapi.LogicType_Time
		pt.NumberType = &thriftapi.NumberType{}
	case "datetime":
		dt.LogicType = thriftapi.LogicType_DateTime
		pt.NumberType = &thriftapi.NumberType{}
	case "timestamp":
		dt.LogicType = thriftapi.LogicType_Timestamp
		pt.NumberType = &thriftapi.NumberType{}
	case "interval":
		dt.LogicType = thriftapi.LogicType_Interval
		pt.NumberType = &thriftapi.NumberType{}
	case "vector", "multivector", "tensor", "tensorarray":
		// Embedding types: vector,dimension,element_type
		if len(parts) < 3 {
			return nil, fmt.Errorf("invalid %s type format, expected: %s,dimension,element_type", baseType, baseType)
		}
		embeddingType, err := parseEmbeddingType(baseType, parts[1], parts[2])
		if err != nil {
			return nil, err
		}
		return embeddingType, nil
	case "sparse":
		// Sparse type: sparse,dimension,value_type,index_type
		if len(parts) < 4 {
			return nil, fmt.Errorf("invalid sparse type format, expected: sparse,dimension,value_type,index_type")
		}
		sparseType, err := parseSparseType(parts[1], parts[2], parts[3])
		if err != nil {
			return nil, err
		}
		return sparseType, nil
	case "array":
		// Array type: array,element_type
		if len(parts) < 2 {
			return nil, fmt.Errorf("invalid array type format, expected: array,element_type")
		}
		dt.LogicType = thriftapi.LogicType_Array
		pt.ArrayType = &thriftapi.ArrayType{}
		elementType, err := parseDataType(strings.Join(parts[1:], ","))
		if err != nil {
			return nil, fmt.Errorf("invalid array element type: %v", err)
		}
		pt.ArrayType.ElementDataType = elementType
	default:
		return nil, fmt.Errorf("unsupported data type: %s", baseType)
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

// ParseConstantValue parses a default value into thrift ConstantExpr
func ParseConstantValue(value interface{}) (*thriftapi.ConstantExpr, error) {
	expr := thriftapi.NewConstantExpr()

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
	case SparseVector:
		// Handle SparseVector type
		expr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
		expr.I64ArrayIdx = make([]int64, len(v.Indices))
		expr.F64ArrayValue = make([]float64, len(v.Values))
		for i, idx := range v.Indices {
			expr.I64ArrayIdx[i] = int64(idx)
		}
		for i, val := range v.Values {
			expr.F64ArrayValue[i] = val
		}
	case *SparseVector:
		// Handle pointer to SparseVector
		if v == nil {
			expr.LiteralType = thriftapi.LiteralType_Null
		} else {
			expr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
			expr.I64ArrayIdx = make([]int64, len(v.Indices))
			expr.F64ArrayValue = make([]float64, len(v.Values))
			for i, idx := range v.Indices {
				expr.I64ArrayIdx[i] = int64(idx)
			}
			for i, val := range v.Values {
				expr.F64ArrayValue[i] = val
			}
		}
	case Array:
		// Handle Array type - convert to CurlyBracketsArray
		expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
		children := make([]*thriftapi.ConstantExpr, 0, len(v.Elements))
		for _, elem := range v.Elements {
			childExpr, err := ParseConstantValue(elem)
			if err != nil {
				return nil, err
			}
			children = append(children, childExpr)
		}
		expr.CurlyBracketsArray = children
	case *Array:
		// Handle pointer to Array
		if v == nil {
			expr.LiteralType = thriftapi.LiteralType_Null
		} else {
			expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
			children := make([]*thriftapi.ConstantExpr, 0, len(v.Elements))
			for _, elem := range v.Elements {
				childExpr, err := ParseConstantValue(elem)
				if err != nil {
					return nil, err
				}
				children = append(children, childExpr)
			}
			expr.CurlyBracketsArray = children
		}
	default:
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

	return expr, nil
}

// parseSliceConstantValue handles slices and arrays for constant expressions
func parseSliceConstantValue(rv reflect.Value, expr *thriftapi.ConstantExpr) (*thriftapi.ConstantExpr, error) {
	if rv.Len() == 0 {
		// Empty slice - cannot determine type, treat as empty integer array
		expr.LiteralType = thriftapi.LiteralType_IntegerArray
		expr.I64ArrayValue = []int64{}
		return expr, nil
	}

	// Determine dimension and element type
	dim := 1
	elemType := rv.Type().Elem()
	for elemType.Kind() == reflect.Slice {
		dim++
		elemType = elemType.Elem()
	}

	// Check if element type is supported
	switch elemType.Kind() {
	case reflect.Int, reflect.Int8, reflect.Int16, reflect.Int32, reflect.Int64:
		// Integer type
		switch dim {
		case 1:
			expr.LiteralType = thriftapi.LiteralType_IntegerArray
			arr := make([]int64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				arr[i] = rv.Index(i).Int()
			}
			expr.I64ArrayValue = arr
		case 2:
			expr.LiteralType = thriftapi.LiteralType_IntegerTensor
			tensor := make([][]int64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				inner := rv.Index(i)
				if inner.Kind() != reflect.Slice {
					return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "2D slice must contain slices")
				}
				tensor[i] = make([]int64, inner.Len())
				for j := 0; j < inner.Len(); j++ {
					tensor[i][j] = inner.Index(j).Int()
				}
			}
			expr.I64TensorValue = tensor
		case 3:
			expr.LiteralType = thriftapi.LiteralType_IntegerTensorArray
			tensorArray := make([][][]int64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				mid := rv.Index(i)
				if mid.Kind() != reflect.Slice {
					return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "3D slice must contain slices")
				}
				tensorArray[i] = make([][]int64, mid.Len())
				for j := 0; j < mid.Len(); j++ {
					inner := mid.Index(j)
					if inner.Kind() != reflect.Slice {
						return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "3D slice must contain slices of slices")
					}
					tensorArray[i][j] = make([]int64, inner.Len())
					for k := 0; k < inner.Len(); k++ {
						tensorArray[i][j][k] = inner.Index(k).Int()
					}
				}
			}
			expr.I64TensorArrayValue = tensorArray
		default:
			return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported slice dimension: %d", dim))
		}
	case reflect.Float32, reflect.Float64:
		// Float type
		switch dim {
		case 1:
			expr.LiteralType = thriftapi.LiteralType_DoubleArray
			arr := make([]float64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				arr[i] = rv.Index(i).Float()
			}
			expr.F64ArrayValue = arr
		case 2:
			expr.LiteralType = thriftapi.LiteralType_DoubleTensor
			tensor := make([][]float64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				inner := rv.Index(i)
				if inner.Kind() != reflect.Slice {
					return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "2D slice must contain slices")
				}
				tensor[i] = make([]float64, inner.Len())
				for j := 0; j < inner.Len(); j++ {
					tensor[i][j] = inner.Index(j).Float()
				}
			}
			expr.F64TensorValue = tensor
		case 3:
			expr.LiteralType = thriftapi.LiteralType_DoubleTensorArray
			tensorArray := make([][][]float64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				mid := rv.Index(i)
				if mid.Kind() != reflect.Slice {
					return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "3D slice must contain slices")
				}
				tensorArray[i] = make([][]float64, mid.Len())
				for j := 0; j < mid.Len(); j++ {
					inner := mid.Index(j)
					if inner.Kind() != reflect.Slice {
						return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), "3D slice must contain slices of slices")
					}
					tensorArray[i][j] = make([]float64, inner.Len())
					for k := 0; k < inner.Len(); k++ {
						tensorArray[i][j][k] = inner.Index(k).Float()
					}
				}
			}
			expr.F64TensorArrayValue = tensorArray
		default:
			return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported slice dimension: %d", dim))
		}
	case reflect.Interface:
		allFloat := true
		allInt := true
		// Mixed numeric elements (`[]any{1, 2.5}`) promote: the integer branch
		// reads only integer kinds, so letting such a slice reach it silently
		// rewrote `2.5` as `0` (`IntegerArray [1, 0]`).
		anyFloat := false
		for i := 0; i < rv.Len(); i++ {
			elem := rv.Index(i).Interface()
			switch elem.(type) {
			case float64:
				anyFloat = true
			case float32:
				anyFloat = true
			case int, int8, int16, int32, int64:
				// An integer element: a valid element, but the array is not
				// all-float. Leaving `allFloat` true here made
				// `[]interface{}{1,2,3}` take the DoubleArray branch, which
				// only reads float32/float64 and so produced `[0,0,0]`.
				allFloat = false
			case nil:
				// ok, null
			default:
				allFloat = false
				allInt = false
				break
			}
			if !allFloat && !allInt {
				break
			}
		}
		// Every element is numeric, but not all of them are integers: the
		// value is a double array, and the integer elements are widened.
		if allInt && anyFloat {
			allInt = false
			allFloat = true
		}

		if allFloat && rv.Len() > 0 {
			// All elements are floats (or numeric and promoted to float) -
			// treat as DoubleArray (matching Python)
			arr := make([]float64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				elem := rv.Index(i).Interface()
				switch v := elem.(type) {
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
			expr.LiteralType = thriftapi.LiteralType_DoubleArray
			expr.F64ArrayValue = arr
		} else if allInt && rv.Len() > 0 {
			// All elements are integers - treat as IntegerArray (matching Python)
			arr := make([]int64, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				elem := rv.Index(i).Interface()
				switch v := elem.(type) {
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
			expr.LiteralType = thriftapi.LiteralType_IntegerArray
			expr.I64ArrayValue = arr
		} else {
			// Mixed types or empty - treat as CurlyBracketsArray
			children := make([]*thriftapi.ConstantExpr, 0, rv.Len())
			for i := 0; i < rv.Len(); i++ {
				elem := rv.Index(i).Interface()
				childExpr, err := ParseConstantValue(elem)
				if err != nil {
					return nil, err
				}
				children = append(children, childExpr)
			}
			expr.LiteralType = thriftapi.LiteralType_CurlyBracketsArray
			expr.CurlyBracketsArray = children
		}
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported slice element type: %v", elemType.Kind()))
	}

	return expr, nil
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
		indices := make([]int64, 0, rv.Len())
		values := make([]int64, 0, rv.Len())
		iter := rv.MapRange()
		for iter.Next() {
			indices = append(indices, iter.Key().Int())
			values = append(values, iter.Value().Int())
		}
		expr.I64ArrayIdx = indices
		expr.I64ArrayValue = values
	case reflect.Float32, reflect.Float64:
		// Sparse double array
		expr.LiteralType = thriftapi.LiteralType_SparseDoubleArray
		indices := make([]int64, 0, rv.Len())
		values := make([]float64, 0, rv.Len())
		iter := rv.MapRange()
		for iter.Next() {
			indices = append(indices, iter.Key().Int())
			values = append(values, iter.Value().Float())
		}
		expr.I64ArrayIdx = indices
		expr.F64ArrayValue = values
	default:
		return nil, NewInfinityException(int(ErrorCodeInvalidConstantType), fmt.Sprintf("Unsupported sparse vector value type: %v", valueType.Kind()))
	}

	return expr, nil
}
