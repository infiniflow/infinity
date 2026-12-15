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
	"testing"

	"github.com/infiniflow/infinity-go-sdk"
	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// TestParseExprColumnReference tests parsing column references
func TestParseExprColumnReference(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"simple column", "c1", "c1"},
		{"column with table", "t1.c1", "t1.c1"},
		{"column with schema", "db.t1.c1", "db.t1.c1"},
		{"special column _row_id", "_row_id", "_row_id()"},
		{"special column _score", "_score", "_score()"},
		{"star", "*", "*"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprConstant tests parsing constant values
func TestParseExprConstant(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"integer", "123", "123"},
		{"negative integer", "-456", "-(456)"},
		{"float", "3.14", "3.140000"},
		{"string single quote", "'hello'", "'hello'"},
		{"string double quote", "\"world\"", "'world'"},
		{"boolean true", "true", "true"},
		{"boolean false", "false", "false"},
		{"null", "null", "NULL"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprComparison tests parsing comparison expressions
func TestParseExprComparison(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"equal", "c1 = 1", "=(c1, 1)"},
		{"not equal", "c1 != 1", "!=(c1, 1)"},
		{"less than", "c1 < 100", "<(c1, 100)"},
		{"greater than", "c1 > 0", ">(c1, 0)"},
		{"less equal", "c1 <= 10", "<=(c1, 10)"},
		{"greater equal", "c1 >= 5", ">=(c1, 5)"},
		{"string comparison", "name = 'test'", "=(name, 'test')"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprLogical tests parsing logical expressions
func TestParseExprLogical(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"and", "c1 = 1 AND c2 = 2", "and(=(c1, 1), =(c2, 2))"},
		{"or", "c1 = 1 OR c2 = 2", "or(=(c1, 1), =(c2, 2))"},
		{"not", "NOT c1 = 1", "not(=(c1, 1))"},
		{"complex", "c1 = 1 AND c2 = 2 OR c3 = 3", "or(and(=(c1, 1), =(c2, 2)), =(c3, 3))"},
		{"not followed by and", "c1 = 1 AND NOT (c2 = 2) AND c3 = 3", "and(=(c1, 1), and(not(=(c2, 2)), =(c3, 3)))"},
		{"not followed by or", "NOT (c2 = 2) OR c3 = 3", "or(not(=(c2, 2)), =(c3, 3))"},
		{"bang not followed by and", "!(c2 = 2) AND c3 = 3", "and(not(=(c2, 2)), =(c3, 3))"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprArithmetic tests parsing arithmetic expressions
func TestParseExprArithmetic(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		// Basic arithmetic with spaces
		{"addition", "c1 + 1", "+(c1, 1)"},
		{"subtraction", "c1 - 1", "-(c1, 1)"},
		{"multiplication", "c1 * 2", "*(c1, 2)"},
		{"division", "c1 / 2", "/(c1, 2)"},
		{"modulo", "c1 % 2", "%(c1, 2)"},

		// Arithmetic without spaces
		{"addition_slim", "c1+1", "+(c1, 1)"},
		{"subtraction_slim", "c1-1", "-(c1, 1)"},
		{"multiplication_slim", "c1*2", "*(c1, 2)"},
		{"division_slim", "c1/2", "/(c1, 2)"},
		{"modulo_slim", "c1%2", "%(c1, 2)"},

		// Multiple operations (left associative)
		{"chain_addition", "c1 + c2 + c3", "+(+(c1, c2), c3)"},
		{"chain_subtraction", "c1 - c2 - c3", "-(-(c1, c2), c3)"},
		{"chain_multiplication", "c1 * c2 * c3", "*(*(c1, c2), c3)"},
		{"chain_division", "c1 / c2 / c3", "/(/(c1, c2), c3)"},
		{"sub_then_add", "c1 - c2 + c3", "+(-(c1, c2), c3)"},
		{"mul_then_div", "c1 * c2 / c3", "/(*(c1, c2), c3)"},
		{"div_then_mod", "c1 / c2 % c3", "%(/(c1, c2), c3)"},
		{"chain_sub_negative", "c1 - c2 - -5", "-(-(c1, c2), -(5))"},
		{"chain_sub_slim", "c1-c2-c3", "-(-(c1, c2), c3)"},

		// Mixed operations (precedence)
		{"add_mul_precedence", "c1 + c2 * c3", "+(c1, *(c2, c3))"},
		{"sub_div_precedence", "c1 - c2 / c3", "-(c1, /(c2, c3))"},
		{"mul_add_precedence", "c1 * c2 + c3", "+(*(c1, c2), c3)"},
		{"div_sub_precedence", "c1 / c2 - c3", "-(/(c1, c2), c3)"},
		{"complex arithmetic", "c1 + c2 * 2", "+(c1, *(c2, 2))"},

		// Operations with negative numbers
		{"add_negative", "c1 + -5", "+(c1, -(5))"},
		{"sub_negative", "c1 - -5", "-(c1, -(5))"},
		{"mul_negative", "c1 * -2", "*(c1, -(2))"},
		{"div_negative", "c1 / -2", "/(c1, -(2))"},

		// Reverse order (number first)
		{"add_reverse", "1 + c1", "+(1, c1)"},
		{"sub_reverse", "10 - c1", "-(10, c1)"},
		{"mul_reverse", "2 * c1", "*(2, c1)"},
		{"div_reverse", "100 / c1", "/(100, c1)"},

		// Multiple terms (left associative)
		{"three_terms_add", "c1 + c2 + c3", "+(+(c1, c2), c3)"},
		{"mixed_three_terms", "c1 + c2 - c3", "-(+(c1, c2), c3)"},
		{"four_terms", "c1 + c2 + c3 + c4", "+(+(+(c1, c2), c3), c4)"},

		// Complex expressions
		{"complex_nested", "c1 * c2 + c3 * c4", "+(*(c1, c2), *(c3, c4))"},
		{"complex_nested2", "(c1 + c2) * (c3 - c4)", "*(+(c1, c2), -(c3, c4))"},
		// Complex expression with all operators - equal precedence groups left
		{"all_operators", "c1 + c2 - c3 * c4 / c5 % c6", "-(+(c1, c2), %(/(*(c3, c4), c5), c6))"},

		// Arithmetic with floats
		{"add_float", "c1 + 3.14", "+(c1, 3.140000)"},
		{"mul_float", "c1 * 2.5", "*(c1, 2.500000)"},
		{"float_arithmetic", "3.14 + 2.5", "+(3.140000, 2.500000)"},

		// Multiple digits
		{"large_numbers", "c1 + 12345", "+(c1, 12345)"},
		{"large_mul", "c1 * 100", "*(c1, 100)"},

		// Column to column operations
		{"col_add_col", "c1 + c2", "+(c1, c2)"},
		{"col_mul_col", "c1 * c2", "*(c1, c2)"},
		{"col_div_col", "c1 / c2", "/(c1, c2)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprFunction tests parsing function calls
func TestParseExprFunction(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		// Basic function calls
		{"function no args", "now()", "now()"},
		{"function single arg", "upper(name)", "upper(name)"},
		{"function multiple args", "substring(name, 1, 5)", "substring(name, 1, 5)"},
		{"aggregate function", "count(*)", "count(*)"},
		{"aggregate with column", "sum(c1)", "sum(c1)"},
		{"aggregate with column and alias", "sum(c1) as sum_c1", "sum(c1) as sum_c1"},

		// Common SQL functions
		{"lower function", "lower(name)", "lower(name)"},
		{"length function", "length(name)", "length(name)"},
		{"concat function", "concat(c1, c2)", "concat(c1, c2)"},
		{"concat multiple args", "concat(c1, c2, c3)", "concat(c1, c2, c3)"},
		{"trim function", "trim(name)", "trim(name)"},
		{"ltrim function", "ltrim(name)", "ltrim(name)"},
		{"rtrim function", "rtrim(name)", "rtrim(name)"},
		{"replace function", "replace(name, 'a', 'b')", "replace(name, 'a', 'b')"},
		{"substring two args", "substring(name, 1)", "substring(name, 1)"},

		// Aggregate functions
		{"avg function", "avg(c1)", "avg(c1)"},
		{"min function", "min(c1)", "min(c1)"},
		{"max function", "max(c1)", "max(c1)"},
		{"count distinct", "count(distinct c1)", "count(distinct c1)"},
		{"count column", "count(c1)", "count(c1)"},
		{"sum distinct", "sum(distinct c1)", "sum(distinct c1)"},

		// Function with expression arguments
		{"function with arithmetic", "abs(c1 + c2)", "abs(+(c1, c2))"},
		{"function with column ref", "upper(t1.name)", "upper(t1.name)"},
		{"nested function", "upper(lower(name))", "upper(lower(name))"},
		{"function with constant", "substring(name, 1, 10)", "substring(name, 1, 10)"},

		// Alias variations
		{"function with alias uppercase", "sum(c1) AS total", "sum(c1) as total"},
		{"function with alias mixed", "avg(c1) As avg_val", "avg(c1) as avg_val"},
		{"column with alias", "c1 as col1", "c1 as col1"},
		{"expression with alias", "c1 + c2 as sum_col", "+(c1, c2) as sum_col"},
		{"complex expression with alias", "upper(c1) as upper_c1", "upper(c1) as upper_c1"},

		// Date/Time functions
		{"date function", "date('2024-01-01')", "date('2024-01-01')"},
		{"datetime function", "datetime('2024-01-01 10:00:00')", "datetime('2024-01-01 10:00:00')"},
		{"year function", "year(date_col)", "year(date_col)"},
		{"month function", "month(date_col)", "month(date_col)"},
		{"day function", "day(date_col)", "day(date_col)"},

		// Math functions
		{"abs function", "abs(c1)", "abs(c1)"},
		{"round function", "round(c1, 2)", "round(c1, 2)"},
		{"ceil function", "ceil(c1)", "ceil(c1)"},
		{"floor function", "floor(c1)", "floor(c1)"},
		{"sqrt function", "sqrt(c1)", "sqrt(c1)"},
		{"power function", "power(c1, 2)", "power(c1, 2)"},
		{"mod function", "mod(c1, 10)", "mod(c1, 10)"},

		// String functions
		{"left function", "left(name, 5)", "left(name, 5)"},
		{"right function", "right(name, 5)", "right(name, 5)"},
		{"instr function", "instr(name, 'test')", "instr(name, 'test')"},
		{"char_length function", "char_length(name)", "char_length(name)"},

		// Window functions
		{"row_number function", "row_number()", "row_number()"},
		{"rank function", "rank()", "rank()"},
		{"dense_rank function", "dense_rank()", "dense_rank()"},

		// Special functions
		{"coalesce function", "coalesce(c1, c2, 0)", "coalesce(c1, c2, 0)"},
		{"nullif function", "nullif(c1, c2)", "nullif(c1, c2)"},
		{"case when simple", "case when c1 > 0 then 'positive' else 'negative' end", "case when >(c1, 0) then 'positive' else 'negative' end"},
		{"case when no else", "case when c1 = 1 then 'one' end", "case when =(c1, 1) then 'one' end"},
		{"case when multiple", "case when c1 > 0 then 'pos' when c1 < 0 then 'neg' else 'zero' end", "case when >(c1, 0) then 'pos' when <(c1, 0) then 'neg' else 'zero' end"},
		{"if function", "if(c1 > 0, 'yes', 'no')", "if(>(c1, 0), 'yes', 'no')"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprIn tests parsing IN expressions
func TestParseExprIn(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"in with integers", "c1 IN (1, 2, 3)", "c1 IN (1, 2, 3)"},
		{"in with strings", "name IN ('a', 'b')", "name IN ('a', 'b')"},
		{"not in", "c1 NOT IN (1, 2)", "c1 NOT IN (1, 2)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprBetween tests parsing BETWEEN expressions
func TestParseExprBetween(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"between integers", "c1 BETWEEN 1 AND 10", "between(c1, 1, 10)"},
		{"between floats", "c1 BETWEEN 0.5 AND 1.5", "between(c1, 0.500000, 1.500000)"},
		{"case in lower bound", "a BETWEEN CASE WHEN b AND c THEN 1 ELSE 2 END AND 3", "between(a, case when and(b, c) then 1 else 2 end, 3)"},
		{"case in upper bound", "a BETWEEN 1 AND case when b and c then 2 else 3 end", "between(a, 1, case when and(b, c) then 2 else 3 end)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprCast tests parsing CAST expressions
func TestParseExprCast(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"cast to int", "CAST(c1 AS INTEGER)", "CAST(c1 AS INTEGER)"},
		{"cast to varchar", "CAST(c1 AS VARCHAR)", "CAST(c1 AS VARCHAR)"},
		{"cast to float", "CAST(c1 AS FLOAT)", "CAST(c1 AS FLOAT)"},
		{"cast with expression", "CAST(c1 + 1 AS INTEGER)", "CAST(+(c1, 1) AS INTEGER)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprParentheses tests parsing expressions with parentheses
func TestParseExprParentheses(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"simple parens", "(c1 = 1)", "=(c1, 1)"},
		{"complex parens", "((c1 = 1))", "=(c1, 1)"},
		{"parens with operator", "(c1 + 1) * 2", "*(+(c1, 1), 2)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprComplex tests complex expressions
func TestParseExprComplex(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{
			"complex filter",
			"c1 = 1 AND (c2 = 2 OR c3 = 3)",
			"and(=(c1, 1), or(=(c2, 2), =(c3, 3)))",
		},
		{
			"with functions",
			"upper(name) = 'TEST' AND age > 18",
			"and(=(upper(name), 'TEST'), >(age, 18))",
		},
		{
			"mixed conditions",
			"c1 IN (1, 2) AND c2 BETWEEN 1 AND 10",
			"and(c1 IN (1, 2), between(c2, 1, 10))",
		},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)
			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprError tests error cases
func TestParseExprError(t *testing.T) {
	tests := []struct {
		name string
		expr string
	}{
		{"empty expression", ""},
		{"invalid expression", "@#$"},
		{"unexpected text after cast", "CAST(a AS INT) extra"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			_, err := infinity.ParseExpr(tt.expr)
			if err == nil {
				t.Errorf("Expected error for expression '%s'", tt.expr)
			}
		})
	}
}

// TestParseFilter tests ParseFilter function
func TestParseFilter(t *testing.T) {
	// Test valid filter
	parsed, err := infinity.ParseFilter("c1 = 1 AND c2 = 2")
	if err != nil {
		t.Fatalf("Failed to parse filter: %v", err)
	}
	if parsed == nil {
		t.Error("Parsed filter should not be nil")
	}

	// Test empty filter
	parsed, err = infinity.ParseFilter("")
	if err != nil {
		t.Errorf("Empty filter should not return error: %v", err)
	}
	if parsed != nil {
		t.Error("Empty filter should return nil")
	}
}

// TestParsedExprToStringRoundTrip tests round-trip conversion
func TestParsedExprToStringRoundTrip(t *testing.T) {
	tests := []struct {
		name string
		expr string
	}{
		{"simple column", "c1"},
		{"integer constant", "123"},
		{"comparison", "c1 = 1"},
		{"function call", "upper(name)"},
		{"logical", "c1 = 1 AND c2 = 2"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Parse the expression
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			// Convert to string
			str := infinity.ParsedExprToString(parsed)
			if str == "" {
				t.Error("ParsedExprToString returned empty string")
			}

			t.Logf("Expression '%s' -> Parsed -> '%s'", tt.expr, str)
		})
	}
}

// TestMapSQLTypeToDataType tests SQL type mapping
func TestMapSQLTypeToDataType(t *testing.T) {
	tests := []struct {
		sqlType   string
		logicType thriftapi.LogicType
	}{
		{"INT", thriftapi.LogicType_Integer},
		{"INTEGER", thriftapi.LogicType_Integer},
		{"BIGINT", thriftapi.LogicType_BigInt},
		{"FLOAT", thriftapi.LogicType_Float},
		{"DOUBLE", thriftapi.LogicType_Double},
		{"VARCHAR", thriftapi.LogicType_Varchar},
		{"TEXT", thriftapi.LogicType_Varchar},
		{"BOOLEAN", thriftapi.LogicType_Boolean},
		{"DATE", thriftapi.LogicType_Date},
		{"JSON", thriftapi.LogicType_Json},
	}

	for _, tt := range tests {
		t.Run(tt.sqlType, func(t *testing.T) {
			// Note: mapSQLTypeToDataType is not exported, so we test via CAST parsing
			expr := "CAST(c1 AS " + tt.sqlType + ")"
			parsed, err := infinity.ParseExpr(expr)
			if err != nil {
				t.Fatalf("Failed to parse CAST expression: %v", err)
			}

			if parsed.Type.CastExpr == nil {
				t.Fatal("CastExpr should not be nil")
			}

			if parsed.Type.CastExpr.DataType.LogicType != tt.logicType {
				t.Errorf("Expected LogicType %v, got %v", tt.logicType, parsed.Type.CastExpr.DataType.LogicType)
			}
		})
	}
}

// TestCastPhysicalType tests that PhysicalType is correctly set in CAST expressions
func TestCastPhysicalType(t *testing.T) {
	tests := []struct {
		sqlType        string
		logicType      thriftapi.LogicType
		hasNumberType  bool
		hasVarcharType bool
	}{
		// Numeric types - should have NumberType
		{"INT", thriftapi.LogicType_Integer, true, false},
		{"INTEGER", thriftapi.LogicType_Integer, true, false},
		{"TINYINT", thriftapi.LogicType_TinyInt, true, false},
		{"SMALLINT", thriftapi.LogicType_SmallInt, true, false},
		{"BIGINT", thriftapi.LogicType_BigInt, true, false},
		{"FLOAT", thriftapi.LogicType_Float, true, false},
		{"DOUBLE", thriftapi.LogicType_Double, true, false},
		{"BOOL", thriftapi.LogicType_Boolean, true, false},
		{"BOOLEAN", thriftapi.LogicType_Boolean, true, false},
		{"DATE", thriftapi.LogicType_Date, true, false},
		{"TIME", thriftapi.LogicType_Time, true, false},
		{"DATETIME", thriftapi.LogicType_DateTime, true, false},
		{"TIMESTAMP", thriftapi.LogicType_Timestamp, true, false},
		{"JSON", thriftapi.LogicType_Json, true, false},

		// String types - should have VarcharType
		{"VARCHAR", thriftapi.LogicType_Varchar, false, true},
		{"TEXT", thriftapi.LogicType_Varchar, false, true},
		{"STRING", thriftapi.LogicType_Varchar, false, true},
	}

	for _, tt := range tests {
		t.Run(tt.sqlType, func(t *testing.T) {
			expr := "CAST(c1 AS " + tt.sqlType + ")"
			parsed, err := infinity.ParseExpr(expr)
			if err != nil {
				t.Fatalf("Failed to parse CAST expression: %v", err)
			}

			if parsed.Type.CastExpr == nil {
				t.Fatal("CastExpr should not be nil")
			}

			dataType := parsed.Type.CastExpr.DataType

			// Verify LogicType
			if dataType.LogicType != tt.logicType {
				t.Errorf("Expected LogicType %v, got %v", tt.logicType, dataType.LogicType)
			}

			// Verify PhysicalType is not nil (this was the bug fix)
			if dataType.PhysicalType == nil {
				t.Fatal("PhysicalType should not be nil")
			}

			// Verify correct PhysicalType subtype
			pt := dataType.PhysicalType
			if tt.hasNumberType && pt.NumberType == nil {
				t.Errorf("Expected NumberType to be set for %s", tt.sqlType)
			}
			if !tt.hasNumberType && pt.NumberType != nil {
				t.Errorf("Expected NumberType to be nil for %s", tt.sqlType)
			}
			if tt.hasVarcharType && pt.VarcharType == nil {
				t.Errorf("Expected VarcharType to be set for %s", tt.sqlType)
			}
			if !tt.hasVarcharType && pt.VarcharType != nil {
				t.Errorf("Expected VarcharType to be nil for %s", tt.sqlType)
			}

			t.Logf("CAST(%s) -> LogicType=%v, PhysicalType.NumberType=%v, PhysicalType.VarcharType=%v",
				tt.sqlType, dataType.LogicType, pt.NumberType != nil, pt.VarcharType != nil)
		})
	}
}

// TestCastWithComplexExpression tests CAST with complex inner expressions
func TestCastWithComplexExpression(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"cast column to int", "CAST(c1 AS INTEGER)", "CAST(c1 AS INTEGER)"},
		{"cast arithmetic to int", "CAST(c1 + 1 AS INTEGER)", "CAST(+(c1, 1) AS INTEGER)"},
		{"cast nested to varchar", "CAST(upper(name) AS VARCHAR)", "CAST(upper(name) AS VARCHAR)"},
		{"cast function result to float", "CAST(abs(c1) AS FLOAT)", "CAST(abs(c1) AS FLOAT)"},
		{"cast expression to double", "CAST(c1 * 2 + c2 AS DOUBLE)", "CAST(+(*(c1, 2), c2) AS DOUBLE)"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse CAST expression: %v", err)
			}

			// Verify CastExpr is properly formed
			if parsed.Type.CastExpr == nil {
				t.Fatal("CastExpr should not be nil")
			}

			// Verify PhysicalType is set
			if parsed.Type.CastExpr.DataType.PhysicalType == nil {
				t.Fatal("PhysicalType should not be nil")
			}

			// Verify the expression can be converted back to string
			result := infinity.ParsedExprToString(parsed)
			t.Logf("Expression '%s' -> '%s' (expected: '%s')", tt.expr, result, tt.expected)

			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestConstantExprTypes tests different constant expression types
func TestConstantExprTypes(t *testing.T) {
	tests := []struct {
		name        string
		expr        string
		literalType thriftapi.LiteralType
	}{
		{"boolean true", "true", thriftapi.LiteralType_Boolean},
		{"boolean false", "false", thriftapi.LiteralType_Boolean},
		{"integer", "42", thriftapi.LiteralType_Int64},
		{"float", "3.14", thriftapi.LiteralType_Double},
		{"string", "'test'", thriftapi.LiteralType_String},
		{"null", "null", thriftapi.LiteralType_Null},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			if parsed.Type.ConstantExpr == nil {
				t.Fatal("ConstantExpr should not be nil")
			}

			if parsed.Type.ConstantExpr.LiteralType != tt.literalType {
				t.Errorf("Expected LiteralType %v, got %v", tt.literalType, parsed.Type.ConstantExpr.LiteralType)
			}
		})
	}
}

// TestBinaryOperatorMapping tests binary operator mapping
func TestBinaryOperatorMapping(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		operator string
	}{
		{"equal", "c1 = 1", "="},
		{"not equal", "c1 != 1", "!="},
		{"less than", "c1 < 1", "<"},
		{"greater than", "c1 > 1", ">"},
		{"less equal", "c1 <= 1", "<="},
		{"greater equal", "c1 >= 1", ">="},
		{"and", "c1 = 1 AND c2 = 2", "and"},
		{"or", "c1 = 1 OR c2 = 2", "or"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}

			// Navigate to the function expression
			var funcExpr *thriftapi.FunctionExpr
			if parsed.Type.FunctionExpr != nil {
				funcExpr = parsed.Type.FunctionExpr
			} else if parsed.Type.FunctionExpr != nil {
				funcExpr = parsed.Type.FunctionExpr
			}

			// For complex expressions, we might need to navigate deeper
			if parsed.Type.FunctionExpr != nil {
				funcExpr = parsed.Type.FunctionExpr
			}

			if funcExpr == nil {
				t.Fatal("FunctionExpr should not be nil")
			}

			if funcExpr.FunctionName != tt.operator {
				t.Errorf("Expected operator '%s', got '%s'", tt.operator, funcExpr.FunctionName)
			}
		})
	}
}

// TestSpecialColumns tests special system columns
func TestSpecialColumns(t *testing.T) {
	specialColumns := []string{
		"_row_id",
		"_create_timestamp",
		"_delete_timestamp",
		"_score",
		"_similarity",
		"_distance",
		"_score_factors",
		"_similarity_factors",
		"_distance_factors",
	}

	for _, col := range specialColumns {
		t.Run(col, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(col)
			if err != nil {
				t.Fatalf("Failed to parse special column '%s': %v", col, err)
			}

			// Special columns should be converted to function calls
			if parsed.Type.FunctionExpr == nil {
				t.Errorf("Special column '%s' should be converted to FunctionExpr", col)
			}

			if parsed.Type.FunctionExpr != nil && parsed.Type.FunctionExpr.FunctionName != col {
				t.Errorf("Expected function name '%s', got '%s'", col, parsed.Type.FunctionExpr.FunctionName)
			}
		})
	}
}

// TestCondition tests condition expressions from Python test_condition.py
func TestCondition(t *testing.T) {
	tests := []struct {
		name     string
		cond     string
		expected string
	}{
		// Basic comparison operators
		{"equal", "c1 = 1", "=(c1, 1)"},
		{"not equal", "c1 != 1", "!=(c1, 1)"},
		{"greater than", "c1 > 1", ">(c1, 1)"},
		{"less than", "c1 < 1", "<(c1, 1)"},
		{"greater equal", "c1 >= 1", ">=(c1, 1)"},
		{"less equal", "c1 <= 1", "<=(c1, 1)"},
		// Complex logical expressions
		{"complex and or", "c1 > 1 and c2 < 2 or c3 = 3.3", "or(and(>(c1, 1), <(c2, 2)), =(c3, 3.300000))"},
		{"negative range", "-8 < c1 and c1 <= -7", "and(<(-(8), c1), <=(c1, -(7)))"},
		// IN expressions
		{"in list", "c1 IN (1,2,3)", "c1 IN (1, 2, 3)"},
		{"not in list", "c1 NOT IN (1,2,3)", "c1 NOT IN (1, 2, 3)"},
		// Parentheses and NOT
		{"complex parens", "(-7 < c1 or 9 <= c1) and (c1 = 3)", "and(or(<(-(7), c1), <=(9, c1)), =(c1, 3))"},
		{"not operator", "!(9 <= c1)", "not(<=(9, c1))"},
		{"not keyword", "NOT c1 = 1", "not(=(c1, 1))"},
		// BETWEEN expressions
		{"between", "c1 BETWEEN 1 AND 10", "between(c1, 1, 10)"},
		// LIKE expressions
		{"like simple", "c1 LIKE '%test%'", "like(c1, '%test%', '\\')"},
		{"like without wildcards", "c1 LIKE 'test'", "like(c1, 'test', '\\')"},
		{"not like simple", "c1 NOT LIKE '%test%'", "not_like(c1, '%test%', '\\')"},
		// Arithmetic in conditions
		{"addition in condition", "c1 + c2 > 10", ">(+(c1, c2), 10)"},
		{"subtraction in condition", "c1 - c2 = 0", "=(-(c1, c2), 0)"},
		{"chained subtraction in condition", "c1 - c2 - c3 > 0", ">(-(-(c1, c2), c3), 0)"},
		{"multiplication in condition", "c1 * 2 < 100", "<(*(c1, 2), 100)"},
		{"complex arithmetic", "(c1 + c2) * c3 > 100", ">(*(+(c1, c2), c3), 100)"},
		// NULL predicates bind between comparisons and arithmetic.
		{"addition is null", "a + 1 IS NULL", "is_null(+(a, 1))"},
		{"subtraction is null", "a - 1 IS NULL", "is_null(-(a, 1))"},
		{"multiplication is null", "a * 2 IS NULL", "is_null(*(a, 2))"},
		{"column on right is null", "1 + a IS NULL", "is_null(+(1, a))"},
		{"arithmetic is not null", "a + 1 IS NOT NULL", "is_not_null(+(a, 1))"},
		{"comparison with null predicate", "a = 1 IS NULL", "=(a, is_null(1))"},
		{"like with null predicate", "a LIKE b IS NULL", "like(a, is_null(b), '\\')"},
		{"between with null predicate", "a BETWEEN 1 AND b IS NULL", "between(a, 1, is_null(b))"},
		// String comparisons
		{"string equal", "name = 'test'", "=(name, 'test')"},
		{"string not equal", "name != 'test'", "!=(name, 'test')"},
		// Function calls in conditions
		{"function in condition", "upper(c1) = 'TEST'", "=(upper(c1), 'TEST')"},
		{"count star", "count(*) > 0", ">(count(*), 0)"},
		// Nested logical expressions (right associative is the current implementation)
		{"triple and", "c1 = 1 AND c2 = 2 AND c3 = 3", "and(=(c1, 1), and(=(c2, 2), =(c3, 3)))"},
		{"triple or", "c1 = 1 OR c2 = 2 OR c3 = 3", "or(=(c1, 1), or(=(c2, 2), =(c3, 3)))"},
		{"mixed logic", "c1 = 1 AND (c2 = 2 OR c3 = 3) AND c4 = 4", "and(=(c1, 1), and(or(=(c2, 2), =(c3, 3)), =(c4, 4)))"},
		// CAST in conditions
		{"cast in condition", "CAST(c1 AS INTEGER) = 1", "=(CAST(c1 AS INTEGER), 1)"},
		{"cast with arithmetic", "CAST(c1 + 1 AS FLOAT) > 0.5", ">(CAST(+(c1, 1) AS FLOAT), 0.500000)"},
		{"cast standalone", "CAST(c1 AS VARCHAR)", "CAST(c1 AS VARCHAR)"},
		{"cast is null", "CAST(a AS INT) IS NULL", "is_null(CAST(a AS INTEGER))"},
		{"cast is not null", "CAST(a AS INT) IS NOT NULL", "is_not_null(CAST(a AS INTEGER))"},
		{"cast in list", "CAST(a AS INT) IN (1, 2)", "CAST(a AS INTEGER) IN (1, 2)"},
		{"cast not in list", "CAST(a AS INT) NOT IN (1, 2)", "CAST(a AS INTEGER) NOT IN (1, 2)"},
		{"cast between", "CAST(a AS INT) BETWEEN 1 AND 5", "between(CAST(a AS INTEGER), 1, 5)"},
		{"cast like", "CAST(a AS VARCHAR) LIKE '1%'", "like(CAST(a AS VARCHAR), '1%', '\\')"},
		{"cast not like", "CAST(a AS VARCHAR) NOT LIKE '1%'", "not_like(CAST(a AS VARCHAR), '1%', '\\')"},
		{"cast and comparison", "CAST(a AS BOOLEAN) AND b = 1", "and(CAST(a AS BOOLEAN), =(b, 1))"},
		{"cast or comparison", "CAST(a AS BOOLEAN) OR b = 1", "or(CAST(a AS BOOLEAN), =(b, 1))"},
		{"cast with quoted parentheses and keywords", "CAST(') AS text NOT IN (1)' AS VARCHAR) IN ('x')", "CAST(') AS text NOT IN (1)' AS VARCHAR) IN ('x')"},
		{"nested cast is null", "CAST(CAST(a AS INT) AS BIGINT) IS NULL", "is_null(CAST(CAST(a AS INTEGER) AS BIGINT))"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			// Parse the condition using ParseFilter
			parsed, err := infinity.ParseFilter(tt.cond)
			if err != nil {
				t.Fatalf("Failed to parse condition '%s': %v", tt.cond, err)
			}

			if parsed == nil {
				t.Fatal("Parsed condition should not be nil")
			}

			// Convert back to string for verification
			result := infinity.ParsedExprToString(parsed)
			t.Logf("Condition '%s' -> '%s' (expected: '%s')", tt.cond, result, tt.expected)

			if result != tt.expected {
				t.Errorf("Expected '%s', got '%s'", tt.expected, result)
			}
		})
	}
}

// TestParseExprInKeepsArgumentsWhoseRunesEndInAQuoteByte checks that every
// element of an IN list survives parsing as its own argument. splitByComma used
// to close a string literal on any rune whose low byte equals the quote byte
// (大 is U+5927, 性 is U+6027), which glued the rest of the list into that
// argument. ParsedExprToString prints the broken tree back as the original
// text, so the round-trip tests above cannot see it: the argument list itself
// has to be checked.
//
// The last three rows pin the edges of the fix: the double-quote branch (丢 is
// U+4E22, its low byte is the double-quote byte) and a value that ends with an
// escaped quote, where the closing quote follows the pair directly.
func TestParseExprInKeepsArgumentsWhoseRunesEndInAQuoteByte(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected []string
	}{
		{"cjk first", "name IN ('大.pdf_para_1', '大.pdf_para_2')", []string{"大.pdf_para_1", "大.pdf_para_2"}},
		{"cjk in the middle", "name IN ('a', '性', 'b')", []string{"a", "性", "b"}},
		{"not in", "name NOT IN ('氧', 'b')", []string{"氧", "b"}},
		{"ascii unchanged", "name IN ('a', 'b')", []string{"a", "b"}},
		{"double-quoted", `name IN ("丢.pdf_para_1", "丢.pdf_para_2")`, []string{"丢.pdf_para_1", "丢.pdf_para_2"}},
		{"value ends with a quote", `name IN ('a''', 'b')`, []string{"a'", "b"}},
		{"value ends with a quote, last", `name IN ('b', 'a''')`, []string{"b", "a'"}},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}
			in := parsed.Type.InExpr
			if in == nil {
				t.Fatalf("Expression '%s' did not parse to an IN node: %s", tt.expr, infinity.ParsedExprToString(parsed))
			}
			if len(in.Arguments) != len(tt.expected) {
				t.Fatalf("Expression '%s' parsed into %d IN arguments, want %d",
					tt.expr, len(in.Arguments), len(tt.expected))
			}
			for i, arg := range in.Arguments {
				c := arg.Type.ConstantExpr
				if c == nil || c.StrValue == nil || *c.StrValue != tt.expected[i] {
					t.Errorf("Argument %d of '%s' = %v, want %q", i, tt.expr, arg.Type, tt.expected[i])
				}
			}
		})
	}
}

// TestParseExprStringLiteralKeepsEscapedQuote checks that a quote escaped by
// QuoteStringLiteral (doubled) comes back as one quote: QuoteStringLiteral and
// splitByOperator already speak that form, parseConstant used to hand the pair
// on untouched, so `QuoteStringLiteral("it's")` never matched a stored `it's`.
func TestParseExprStringLiteralKeepsEscapedQuote(t *testing.T) {
	for _, value := range []string{"it's", "a''b", "O'Neil", "plain"} {
		expr := "name = " + infinity.QuoteStringLiteral(value)
		parsed, err := infinity.ParseExpr(expr)
		if err != nil {
			t.Fatalf("Failed to parse expression '%s': %v", expr, err)
		}
		fn := parsed.Type.FunctionExpr
		if fn == nil || len(fn.Arguments) != 2 {
			t.Fatalf("Expression '%s' did not parse to a binary node: %s", expr, infinity.ParsedExprToString(parsed))
		}
		c := fn.Arguments[1].Type.ConstantExpr
		if c == nil || c.StrValue == nil || *c.StrValue != value {
			t.Errorf("'%s' parsed its right-hand literal as %v, want %q", expr, c, value)
		}
	}

	// The same escape inside an IN list, and inside RegexFilter.
	inParsed, err := infinity.ParseExpr("name IN (" + infinity.QuoteStringLiteral("it's") + ", 'other')")
	if err != nil {
		t.Fatalf("Failed to parse the IN expression: %v", err)
	}
	if in := inParsed.Type.InExpr; in == nil || len(in.Arguments) != 2 ||
		*in.Arguments[0].Type.ConstantExpr.StrValue != "it's" || *in.Arguments[1].Type.ConstantExpr.StrValue != "other" {
		t.Fatalf("IN list with an escaped quote parsed to %s", infinity.ParsedExprToString(inParsed))
	}
	reParsed, err := infinity.ParseExpr(infinity.RegexFilter("content", "(?i)it's a match"))
	if err != nil {
		t.Fatalf("Failed to parse the regex filter: %v", err)
	}
	fn := reParsed.Type.FunctionExpr
	if fn == nil || len(fn.Arguments) != 2 || *fn.Arguments[1].Type.ConstantExpr.StrValue != "(?i)it's a match" {
		t.Fatalf("RegexFilter with an escaped quote parsed to %s", infinity.ParsedExprToString(reParsed))
	}
}

// TestParseExprLoneQuoteIsAnError checks that a lone quote character is
// rejected as an ordinary parse error instead of panicking. parseConstant
// strips both ends off anything that starts and ends with a quote, so
// `name = '` used to slice out of range and take the caller down; the
// len(expr) >= 2 guard exists for this case and nothing else asserted it.
func TestParseExprLoneQuoteIsAnError(t *testing.T) {
	for _, tt := range []struct {
		name string
		expr string
	}{
		{"single quote", "name = '"},
		{"double quote", `name = "`},
	} {
		t.Run(tt.name, func(t *testing.T) {
			defer func() {
				if r := recover(); r != nil {
					t.Fatalf("ParseExpr(%q) panicked: %v", tt.expr, r)
				}
			}()
			parsed, err := infinity.ParseExpr(tt.expr)
			if err == nil {
				t.Fatalf("ParseExpr(%q) = %s, want an error", tt.expr, infinity.ParsedExprToString(parsed))
			}
		})
	}
}

// TestParsedExprToStringReEscapesStringConstants checks that a decoded string
// constant is printed back as a literal that reads the same. parseConstant
// folds the doubled-quote escape, so printing has to restore it. With a plain
// wrap, an IN list whose first value ends with a quote printed as
// `name IN ('it's', 'other')`, which reads back as a single argument.
func TestParsedExprToStringReEscapesStringConstants(t *testing.T) {
	for _, tt := range []struct{ expr, want string }{
		{"name = 'it''s'", "=(name, 'it''s')"},
		{"name = 'a''''b'", "=(name, 'a''''b')"},
		{"name IN ('it''s', 'other')", "name IN ('it''s', 'other')"},
		{`name = "it's"`, "=(name, 'it''s')"},
		{"name = 'plain'", "=(name, 'plain')"},
		{"name = ''", "=(name, '')"},
	} {
		parsed, err := infinity.ParseExpr(tt.expr)
		if err != nil {
			t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
		}
		if got := infinity.ParsedExprToString(parsed); got != tt.want {
			t.Errorf("ParsedExprToString(ParseExpr('%s')) = %s, want %s", tt.expr, got, tt.want)
		}
	}
}

// TestParseExprParenthesesInsideStringLiterals checks that a parenthesis inside
// a string literal does not count towards the grouping around it. An unmatched
// one used to make the enclosing group look unbalanced, so the group was not
// unwrapped and the predicate inside it was lost or misparsed.
func TestParseExprParenthesesInsideStringLiterals(t *testing.T) {
	tests := []struct {
		name     string
		expr     string
		expected string
	}{
		{"open paren in group", "(name = 'draft (v2')", "=(name, 'draft (v2')"},
		{"close paren in group", "(name = 'v2)')", "=(name, 'v2)')"},
		{"close paren ends literal", "(name = ')') AND (c1 = 1)", "and(=(name, ')'), =(c1, 1))"},
		{"double-quoted literal", `(name = "a (b")`, "=(name, 'a (b')"},
		{"escaped quote before paren", "(name = 'it''s (draft')", "=(name, 'it''s (draft')"},
		{"like in nested group", "kb_id IN ('kb1') AND ((title LIKE 'draft (v2%'))", "and(kb_id IN ('kb1'), like(title, 'draft (v2%', '\\'))"},
		{"function in nested group", "kb_id IN ('kb1') AND ((json_contains(meta, '$.a', '\"x (y\"')))", "and(kb_id IN ('kb1'), json_contains(meta, '$.a', '\"x (y\"'))"},
	}

	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			parsed, err := infinity.ParseExpr(tt.expr)
			if err != nil {
				t.Fatalf("Failed to parse expression '%s': %v", tt.expr, err)
			}
			result := infinity.ParsedExprToString(parsed)
			if result != tt.expected {
				t.Errorf("Expression '%s': expected '%s', got '%s'", tt.expr, tt.expected, result)
			}
		})
	}
}
