// Copyright 2026 The InfiniFlow Authors. All Rights Reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//      http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

package infinity

import (
	"encoding/binary"
	"math"
	"testing"

	thriftapi "github.com/infiniflow/infinity-go-sdk/internal/thrift"
)

// The column decoders must read the bytes the server actually writes.
//
// The server packs one blob per column, and the client used to have no case for
// DATE, DATETIME, TIMESTAMP, INTERVAL or JSON, so those columns came back as a
// single []byte for the whole column. bf16 was decoded as an IEEE half (1.0 read
// back as 1.875) and an f16 subnormal came back as half its value.

func le32(v uint32) []byte {
	b := make([]byte, 4)
	binary.LittleEndian.PutUint32(b, v)
	return b
}

func TestDateColumnDecodesTooManyRowsAsOneBlob(t *testing.T) {
	// Two DATE rows, i32 days since the epoch.
	data := append(le32(uint32(int32(19000))), le32(uint32(int32(19001)))...)
	got := parseColumnVectorsJoined(thriftapi.ColumnType_ColumnDate, nil, [][]byte{data}, nil)
	if len(got) != 2 {
		t.Fatalf("expected 2 DATE values, got %d: %v", len(got), got)
	}
	if got[0].(int32) != 19000 || got[1].(int32) != 19001 {
		t.Fatalf("unexpected DATE values: %v", got)
	}
}

func TestJsonColumnDecodesAsStrings(t *testing.T) {
	body := []byte(`{"a":1}`)
	row := append(le32(uint32(len(body))), body...)
	got := parseColumnVectorsJoined(thriftapi.ColumnType_ColumnJson, nil, [][]byte{row}, nil)
	if len(got) != 1 || got[0].(string) != `{"a":1}` {
		t.Fatalf("unexpected JSON column: %v", got)
	}
}

func TestBFloat16IsTheTopHalfOfAFloat32(t *testing.T) {
	// 1.0f32 is 0x3f800000; its bf16 form is the top half, 0x3f80.
	data := make([]byte, 2)
	binary.LittleEndian.PutUint16(data, 0x3f80)
	pt := &thriftapi.PhysicalType{}
	got := parseColumnVectorsJoined(
		thriftapi.ColumnType_ColumnBFloat16,
		pt,
		[][]byte{data},
		nil,
	)
	if len(got) != 1 {
		t.Fatalf("expected one value, got %v", got)
	}
	if f := got[0].(float32); f != 1.0 {
		t.Fatalf("bf16 0x3f80 must widen to 1.0, got %v", f)
	}
}

func TestFloat16SubnormalIsNotHalved(t *testing.T) {
	// 0x0001 is the smallest positive subnormal, 2^-24.
	data := make([]byte, 2)
	binary.LittleEndian.PutUint16(data, 0x0001)
	got := parseColumnVectorsJoined(
		thriftapi.ColumnType_ColumnFloat16,
		nil,
		[][]byte{data},
		nil,
	)
	want := math.Pow(2, -24)
	if f := float64(got[0].(float32)); math.Abs(f-want) > 1e-15 {
		t.Fatalf("f16 0x0001 must widen to %v, got %v", want, f)
	}
}

func TestArrayVarcharElementUsesALengthPrefix(t *testing.T) {
	// One row of ARRAY(VARCHAR) holding one element: count=1, then u32 length +
	// bytes. A NUL-terminated reader consumed the length bytes as the string.
	elem := []byte("abc")
	row := append(le32(1), le32(uint32(len(elem)))...)
	row = append(row, elem...)
	/*
		`parseArrayVector` takes the element type from the physical type, so the
		row is decoded through it rather than through the column switch.
	*/
	arrayType := &thriftapi.ArrayType{
		ElementDataType: &thriftapi.DataType{
			LogicType:    thriftapi.LogicType_Varchar,
			PhysicalType: &thriftapi.PhysicalType{VarcharType: &thriftapi.VarcharType{}},
		},
	}
	got := parseArrayVector(row, arrayType)
	if len(got) != 1 {
		t.Fatalf("expected one array row, got %v", got)
	}
	inner := got[0].([]interface{})
	if len(inner) != 1 || inner[0].(string) != "abc" {
		t.Fatalf("expected [\"abc\"], got %v", inner)
	}
}

func TestIntegerInterfaceSliceEncodesAsIntegers(t *testing.T) {
	values := []interface{}{1, 2, 3}
	expr, err := ParseConstantValue(values)
	if err != nil {
		t.Fatalf("ParseConstantValue: %v", err)
	}
	if expr.LiteralType != thriftapi.LiteralType_IntegerArray {
		t.Fatalf("[]interface{}{1,2,3} must be an IntegerArray, got %v", expr.LiteralType)
	}
	if len(expr.I64ArrayValue) != 3 || expr.I64ArrayValue[0] != 1 {
		t.Fatalf("unexpected values: %v", expr.I64ArrayValue)
	}
}

func TestNestedArrayRowBoundaries(t *testing.T) {
	// ARRAY(ARRAY(INT)) with two rows: [[1,2],[3]] and [[4]].
	// Each element is `u32 count` + i32 values, and the outer row is
	// `u32 count` + that many elements. A reader without a nested-array arm
	// could not advance past the first inner element, stopped the inner loop,
	// and then treated the rest of the row as further rows.
	inner := func(vals ...int32) []byte {
		out := le32(uint32(len(vals)))
		for _, v := range vals {
			out = append(out, le32(uint32(v))...)
		}
		return out
	}
	row := func(elems ...[]byte) []byte {
		out := le32(uint32(len(elems)))
		for _, e := range elems {
			out = append(out, e...)
		}
		return out
	}
	data := append(row(inner(1, 2), inner(3)), row(inner(4))...)

	arrayType := &thriftapi.ArrayType{
		ElementDataType: &thriftapi.DataType{
			LogicType: thriftapi.LogicType_Array,
			PhysicalType: &thriftapi.PhysicalType{
				ArrayType: &thriftapi.ArrayType{
					ElementDataType: &thriftapi.DataType{
						LogicType:    thriftapi.LogicType_Integer,
						PhysicalType: &thriftapi.PhysicalType{},
					},
				},
			},
		},
	}
	got := parseArrayVector(data, arrayType)
	if len(got) != 2 {
		t.Fatalf("expected two rows, got %d: %v", len(got), got)
	}
	first := got[0].([]interface{})
	if len(first) != 2 {
		t.Fatalf("first row should hold two inner arrays, got %v", first)
	}
	if a := first[0].([]interface{}); len(a) != 2 || a[0].(int32) != 1 || a[1].(int32) != 2 {
		t.Fatalf("first inner array is %v", a)
	}
	if b := first[1].([]interface{}); len(b) != 1 || b[0].(int32) != 3 {
		t.Fatalf("second inner array is %v", b)
	}
	second := got[1].([]interface{})
	if len(second) != 1 {
		t.Fatalf("second row should hold one inner array, got %v", second)
	}
}

func TestMixedNumericInterfaceSlicePromotesToDouble(t *testing.T) {
	// `[]any{1, 2.5}` used to be announced as an IntegerArray and encoded as
	// `[1, 0]`: the integer branch reads only integer kinds, so the float was
	// dropped. It has to be a DoubleArray with the integer widened.
	values := []interface{}{1, 2.5}
	expr, err := ParseConstantValue(values)
	if err != nil {
		t.Fatalf("ParseConstantValue: %v", err)
	}
	if expr.LiteralType != thriftapi.LiteralType_DoubleArray {
		t.Fatalf("[]interface{}{1,2.5} must be a DoubleArray, got %v", expr.LiteralType)
	}
	if len(expr.F64ArrayValue) != 2 || expr.F64ArrayValue[0] != 1 || expr.F64ArrayValue[1] != 2.5 {
		t.Fatalf("unexpected values: %v", expr.F64ArrayValue)
	}
}

func TestFilterOptionIsCaseInsensitive(t *testing.T) {
	// The parameter loop skips `filter` in any case, so a lookup that only
	// knew the lower-case spelling left the call unfiltered.
	for _, key := range []string{"filter", "Filter", "FILTER"} {
		expr, err := getSearchOptionalFilterFromOptParams(map[string]string{key: "id > 1"})
		if err != nil {
			t.Fatalf("%s: %v", key, err)
		}
		if expr == nil {
			t.Fatalf("%s was ignored: the query runs unfiltered", key)
		}
	}
}
