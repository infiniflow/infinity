// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Typed scalar function sets, mirroring the reference's
//! `ScalarFunctionSet` / `ScalarFunction` and `RegisterAddFunction`
//! (`src/function/scalar/add_impl.cpp`).
//!
//! The executor's row evaluator is untyped (`Value::Int(i64)`); this module is
//! the typed view used by the scalar-function unit tests: overload resolution
//! produces the reference's `+(TinyInt, TinyInt)->TinyInt` signature, and
//! [`add`] performs the per-width checked arithmetic of
//! `ScalarFunction::BinaryFunctionWithFailure<..., AddFunction>` — an overflow
//! is a NULL result, not a wrapped value.

use std::fmt;

/// The reference's `LogicalType`, limited to the scalar overloads registered
/// for `+`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScalarType {
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    HugeInt,
    Float16,
    BFloat16,
    Float,
    Double,
    Decimal,
    Varchar,
    Date,
    Time,
    DateTime,
    Timestamp,
    Interval,
    /// C++ `kMixed`; `LogicalType2Str` renders it as `Heterogeneous`.
    Mixed,
}

impl ScalarType {
    /// C++ `LogicalType2Str`.
    pub fn type_name(self) -> &'static str {
        const NAMES: &[(ScalarType, &str)] = &[
            (ScalarType::TinyInt, "TinyInt"),
            (ScalarType::SmallInt, "SmallInt"),
            (ScalarType::Integer, "Integer"),
            (ScalarType::BigInt, "BigInt"),
            (ScalarType::HugeInt, "HugeInt"),
            (ScalarType::Float16, "Float16"),
            (ScalarType::BFloat16, "BFloat16"),
            (ScalarType::Float, "Float"),
            (ScalarType::Double, "Double"),
            (ScalarType::Decimal, "Decimal"),
            (ScalarType::Varchar, "Varchar"),
            (ScalarType::Date, "Date"),
            (ScalarType::Time, "Time"),
            (ScalarType::DateTime, "DateTime"),
            (ScalarType::Timestamp, "Timestamp"),
            (ScalarType::Interval, "Interval"),
            (ScalarType::Mixed, "Heterogeneous"),
        ];
        NAMES
            .iter()
            .find(|(candidate, _)| *candidate == self)
            .map(|(_, name)| *name)
            .unwrap_or("Heterogeneous")
    }
}

/// C++ `ScalarFunction`: a concrete overload of one function name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalarFunction {
    pub name: String,
    pub arguments: Vec<ScalarType>,
    pub return_type: ScalarType,
}

impl fmt::Display for ScalarFunction {
    /// C++ `ScalarFunction::ToString`: `+(TinyInt, TinyInt)->TinyInt`; a
    /// zero-argument function prints as `name()` with no return type.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.arguments.is_empty() {
            return write!(f, "{}()", self.name);
        }
        let args: Vec<&str> = self.arguments.iter().map(|t| t.type_name()).collect();
        write!(
            f,
            "{}({})->{}",
            self.name,
            args.join(", "),
            self.return_type.type_name()
        )
    }
}

/// C++ `ScalarFunctionSet`: the registered overloads of one function name.
#[derive(Debug, Clone, Default)]
pub struct ScalarFunctionSet {
    pub name: String,
    pub functions: Vec<ScalarFunction>,
}

macro_rules! zero_arg_function_set {
    ($fn_name:ident, $name:literal, $return_type:expr) => {
        pub fn $fn_name() -> Self {
            Self {
                name: $name.to_string(),
                functions: vec![ScalarFunction {
                    name: $name.to_string(),
                    arguments: Vec::new(),
                    return_type: $return_type,
                }],
            }
        }
    };
}

impl ScalarFunctionSet {
    /// `RegisterAddFunction`: every `+` overload in registration order.
    pub fn add_function_set() -> Self {
        use ScalarType::*;
        let binary = |arguments: [ScalarType; 2], return_type: ScalarType| ScalarFunction {
            name: "+".to_string(),
            arguments: arguments.to_vec(),
            return_type,
        };
        Self {
            name: "+".to_string(),
            functions: vec![
                binary([TinyInt, TinyInt], TinyInt),
                binary([SmallInt, SmallInt], SmallInt),
                binary([Integer, Integer], Integer),
                binary([BigInt, BigInt], BigInt),
                binary([HugeInt, HugeInt], HugeInt),
                binary([Float16, Float16], Float16),
                binary([BFloat16, BFloat16], BFloat16),
                binary([Float, Float], Float),
                binary([Double, Double], Double),
                binary([Decimal, Decimal], Decimal),
                binary([Date, Interval], Date),
                binary([Interval, Date], Date),
                binary([Time, Interval], Time),
                binary([Interval, Time], Time),
                binary([DateTime, Interval], DateTime),
                binary([Interval, DateTime], DateTime),
                binary([Timestamp, Interval], Timestamp),
                binary([Interval, Timestamp], Timestamp),
                binary([Mixed, BigInt], Mixed),
                binary([BigInt, Mixed], Mixed),
                binary([Mixed, Double], Mixed),
                binary([Double, Mixed], Mixed),
                binary([Mixed, Mixed], Mixed),
            ],
        }
    }

    // `RegisterCurrentDateFunction`, `RegisterCurrentTimeFunction` and
    // `RegisterCurrentTimestampFunction`: zero-argument current*() overloads.
    zero_arg_function_set!(current_date_function_set, "current_date", ScalarType::Date);
    zero_arg_function_set!(current_time_function_set, "current_time", ScalarType::Time);
    zero_arg_function_set!(
        current_timestamp_function_set,
        "current_timestamp",
        ScalarType::Timestamp
    );

    /// `RegisterEpochFunction`: `epoch(Date|DateTime|Timestamp)->BigInt`.
    pub fn epoch_function_set() -> Self {
        let overload = |argument: ScalarType| ScalarFunction {
            name: "epoch".to_string(),
            arguments: vec![argument],
            return_type: ScalarType::BigInt,
        };
        Self {
            name: "epoch".to_string(),
            functions: vec![
                overload(ScalarType::Date),
                overload(ScalarType::DateTime),
                overload(ScalarType::Timestamp),
            ],
        }
    }

    /// C++ `ScalarFunctionSet::GetMostMatchFunction`: the overload whose
    /// argument types match exactly.
    pub fn most_match_function(&self, arguments: &[ScalarType]) -> Option<&ScalarFunction> {
        self.functions
            .iter()
            .find(|function| function.arguments == arguments)
    }
}

/// One typed input/result column; a `None` slot is NULL.
#[derive(Debug, Clone, PartialEq)]
pub enum TypedColumn {
    TinyInt(Vec<Option<i8>>),
    SmallInt(Vec<Option<i16>>),
    Integer(Vec<Option<i32>>),
    BigInt(Vec<Option<i64>>),
    Float(Vec<Option<f32>>),
    Double(Vec<Option<f64>>),
}

impl TypedColumn {
    pub fn scalar_type(&self) -> ScalarType {
        match self {
            TypedColumn::TinyInt(_) => ScalarType::TinyInt,
            TypedColumn::SmallInt(_) => ScalarType::SmallInt,
            TypedColumn::Integer(_) => ScalarType::Integer,
            TypedColumn::BigInt(_) => ScalarType::BigInt,
            TypedColumn::Float(_) => ScalarType::Float,
            TypedColumn::Double(_) => ScalarType::Double,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            TypedColumn::TinyInt(v) => v.len(),
            TypedColumn::SmallInt(v) => v.len(),
            TypedColumn::Integer(v) => v.len(),
            TypedColumn::BigInt(v) => v.len(),
            TypedColumn::Float(v) => v.len(),
            TypedColumn::Double(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn map_binary<T: Copy, U>(
    a: &[Option<T>],
    b: &[Option<T>],
    f: impl Fn(T, T) -> Option<U>,
) -> Vec<Option<U>> {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.zip(*y).and_then(|(x, y)| f(x, y)))
        .collect()
}

macro_rules! elementwise_add {
    ($($variant:ident => $op:expr),+ $(,)?) => {
        /// C++ `AddFunction::Run` for every width with a registered overload:
        /// `checked_add`, NULL when the result overflows or is not finite.
        pub fn add(left: &TypedColumn, right: &TypedColumn) -> Option<TypedColumn> {
            Some(match (left, right) {
                $(
                    (TypedColumn::$variant(a), TypedColumn::$variant(b)) => {
                        TypedColumn::$variant(map_binary(a, b, $op))
                    }
                )+
                _ => return None,
            })
        }
    };
}

elementwise_add! {
    TinyInt => |x: i8, y: i8| x.checked_add(y),
    SmallInt => |x: i16, y: i16| x.checked_add(y),
    Integer => |x: i32, y: i32| x.checked_add(y),
    BigInt => |x: i64, y: i64| x.checked_add(y),
    Float => |x: f32, y: f32| {
        let sum = x + y;
        sum.is_finite().then_some(sum)
    },
    Double => |x: f64, y: f64| {
        let sum = x + y;
        sum.is_finite().then_some(sum)
    },
}

#[cfg(test)]
#[path = "scalar_tests_ut.rs"]
mod tests;
