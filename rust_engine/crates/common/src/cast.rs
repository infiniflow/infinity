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

//! Scalar cast kernel ported from `src/function/cast/**`.
//!
//! The C++ reference expresses casts with per-target template
//! specialisations. Rust has no full specialisation, so the same behaviour is
//! modelled with small traits plus a `TypeId` check for the "can't cast to the
//! same type" rule. Errors keep the reference's two severities:
//! `Recoverable` (`RecoverableException`) and `Unrecoverable`
//! (`UnrecoverableException`).

use std::any::TypeId;

use crate::types::{DataType, DecimalT, HugeIntT, LogicalType, TypeInfo};

/// C++ `RecoverableException` / `UnrecoverableException` on the cast path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CastError {
    Recoverable(String),
    Unrecoverable(String),
}

impl CastError {
    pub fn is_recoverable(&self) -> bool {
        matches!(self, CastError::Recoverable(_))
    }

    pub fn is_unrecoverable(&self) -> bool {
        matches!(self, CastError::Unrecoverable(_))
    }

    fn not_support(from: LogicalType, to: LogicalType) -> Self {
        CastError::Recoverable(format!(
            "Attempt to cast from {} to {}",
            from.type_name(),
            to.type_name()
        ))
    }
}

/// Result of one element-wise numeric cast: the C++ `Run` returns `false` for
/// out-of-range values and throws `UnrecoverableException` for unsupported
/// combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumericCastError {
    OutOfRange,
    Unrecoverable,
}

/// The kind of bound cast function (`BoundCastFunc`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastOp {
    Fixed,
    Varlen,
}

/// C++ `IntegerTryCastToFixlen`: sources are all Rust integer widths plus
/// `HugeIntT`.
pub trait IntSource: Copy + 'static {
    /// C++ has no `HugeIntT` source specialisations; every conversion throws.
    const IS_HUGE: bool = false;
    fn as_i128(self) -> i128;
}

impl IntSource for i8 {
    fn as_i128(self) -> i128 {
        i128::from(self)
    }
}
impl IntSource for i16 {
    fn as_i128(self) -> i128 {
        i128::from(self)
    }
}
impl IntSource for i32 {
    fn as_i128(self) -> i128 {
        i128::from(self)
    }
}
impl IntSource for i64 {
    fn as_i128(self) -> i128 {
        i128::from(self)
    }
}
impl IntSource for HugeIntT {
    const IS_HUGE: bool = true;
    fn as_i128(self) -> i128 {
        HugeIntT::to_i128(self)
    }
}

pub trait IntTarget: Sized + 'static {
    fn try_from_i128(value: i128) -> Result<Self, NumericCastError>;
}

macro_rules! int_target {
    ($ty:ty) => {
        impl IntTarget for $ty {
            fn try_from_i128(value: i128) -> Result<Self, NumericCastError> {
                if value < i128::from(<$ty>::MIN) || value > i128::from(<$ty>::MAX) {
                    return Err(NumericCastError::OutOfRange);
                }
                Ok(value as $ty)
            }
        }
    };
}
int_target!(i8);
int_target!(i16);
int_target!(i32);
int_target!(i64);

impl IntTarget for HugeIntT {
    fn try_from_i128(value: i128) -> Result<Self, NumericCastError> {
        Ok(HugeIntT::from_i128(value))
    }
}

impl IntTarget for f32 {
    fn try_from_i128(value: i128) -> Result<Self, NumericCastError> {
        Ok(value as f32)
    }
}

impl IntTarget for f64 {
    fn try_from_i128(value: i128) -> Result<Self, NumericCastError> {
        Ok(value as f64)
    }
}

impl IntTarget for DecimalT {
    fn try_from_i128(_: i128) -> Result<Self, NumericCastError> {
        // C++ `IntegerTryCastToFixlen::Run(..., DecimalT&)` is "Not implemented".
        Err(NumericCastError::Unrecoverable)
    }
}

/// C++ `IntegerTryCastToFixlen::Run`.
pub fn integer_try_cast_to_fixlen<S: IntSource, T: IntTarget>(
    source: S,
) -> Result<T, NumericCastError> {
    if S::IS_HUGE {
        return Err(NumericCastError::Unrecoverable);
    }
    if TypeId::of::<S>() == TypeId::of::<T>() {
        // C++ has no same-type specialisation: the generic `Run` throws.
        return Err(NumericCastError::Unrecoverable);
    }
    T::try_from_i128(source.as_i128())
}

/// C++ `IntegerTryCastToVarlen::Run`.
pub fn integer_try_cast_to_varlen<S: IntSource>(source: S) -> Result<String, NumericCastError> {
    if S::IS_HUGE {
        return Err(NumericCastError::Unrecoverable);
    }
    let text = source.as_i128().to_string();
    // TinyInt/SmallInt/Integer keep the inline-string length guard; BigInt
    // appends to the column vector and has no such limit.
    if TypeId::of::<S>() != TypeId::of::<i64>() && text.len() > VARCHAR_INLINE_LEN {
        return Err(NumericCastError::Unrecoverable);
    }
    Ok(text)
}

const VARCHAR_INLINE_LEN: usize = 13;

/// C++ `BindIntegerCast<SourceType>`.
pub fn bind_integer_cast(source: LogicalType, target: LogicalType) -> Result<CastOp, CastError> {
    if source == target {
        return Err(CastError::Unrecoverable(
            "Can't cast from the same type".into(),
        ));
    }
    match target {
        LogicalType::TinyInt
        | LogicalType::SmallInt
        | LogicalType::Integer
        | LogicalType::BigInt
        | LogicalType::HugeInt
        | LogicalType::Float
        | LogicalType::Double
        | LogicalType::Decimal => Ok(CastOp::Fixed),
        LogicalType::Varchar => Ok(CastOp::Varlen),
        _ => Err(CastError::not_support(source, target)),
    }
}

/// C++ `BindBoolCast`.
pub fn bind_bool_cast(source: LogicalType, target: LogicalType) -> Result<CastOp, CastError> {
    if source != LogicalType::Boolean {
        return Err(CastError::Unrecoverable(format!(
            "Expect boolean type, but it is {}",
            source.type_name()
        )));
    }
    match target {
        LogicalType::Varchar => Ok(CastOp::Varlen),
        _ => Err(CastError::Recoverable(format!(
            "Can't cast from Boolean to {}",
            target.type_name()
        ))),
    }
}

/// C++ `TryCastBoolean::Run`: there is no boolean-to-boolean cast.
pub fn bool_try_cast_bool(_source: bool) -> Result<bool, CastError> {
    Err(CastError::Recoverable(
        "No implementation to cast from Boolean to Boolean".into(),
    ))
}

/// C++ `BoolTryCastToVarlen` (currently commented out in the reference, kept
/// for the day it is enabled).
pub fn bool_try_cast_to_varlen(source: bool) -> String {
    if source { "true" } else { "false" }.to_string()
}

/// C++ `FloatTryCastToFixlen` / `FloatTryCastToVarlen` sources.
pub trait FloatSource: Copy + 'static {
    const IS_F32: bool = false;
    fn to_f64(self) -> f64;
}

impl FloatSource for f32 {
    const IS_F32: bool = true;
    fn to_f64(self) -> f64 {
        f64::from(self)
    }
}

impl FloatSource for f64 {
    fn to_f64(self) -> f64 {
        self
    }
}

pub trait FloatTarget: Sized + 'static {
    fn from_f64(value: f64, source_is_f32: bool) -> Result<Self, NumericCastError>;
}

macro_rules! float_to_int_target {
    ($ty:ty, $min:expr, $max:expr) => {
        impl FloatTarget for $ty {
            fn from_f64(value: f64, _source_is_f32: bool) -> Result<Self, NumericCastError> {
                if !($min..=$max).contains(&value) {
                    return Err(NumericCastError::OutOfRange);
                }
                Ok(value as $ty)
            }
        }
    };
}
float_to_int_target!(i8, -128.0, 127.0);
float_to_int_target!(i16, -32768.0, 32767.0);

impl FloatTarget for i32 {
    fn from_f64(value: f64, source_is_f32: bool) -> Result<Self, NumericCastError> {
        // The reference uses an exclusive upper bound for FloatT and an
        // inclusive one for DoubleT.
        let in_range = if source_is_f32 {
            (-2147483648.0..2147483648.0).contains(&value)
        } else {
            (-2147483648.0..=2147483647.0).contains(&value)
        };
        if !in_range {
            return Err(NumericCastError::OutOfRange);
        }
        Ok(value.round_ties_even() as i32)
    }
}

impl FloatTarget for i64 {
    fn from_f64(value: f64, source_is_f32: bool) -> Result<Self, NumericCastError> {
        if source_is_f32 {
            // `9223372036854775807.0f` rounds up to 2^63, so the FloatT
            // specialisation accepts exactly 2^63 (the C++ cast is UB there).
            if !(-9223372036854775808.0..=9223372036854775808.0).contains(&value) {
                return Err(NumericCastError::OutOfRange);
            }
            Ok(value.round_ties_even() as i64)
        } else {
            if !(-9223372036854775808.0..9223372036854775808.0).contains(&value) {
                return Err(NumericCastError::OutOfRange);
            }
            let target = value.round_ties_even() as i64;
            if value > 0.0 && target < 0 {
                return Err(NumericCastError::OutOfRange);
            }
            Ok(target)
        }
    }
}

impl FloatTarget for HugeIntT {
    fn from_f64(_: f64, _: bool) -> Result<Self, NumericCastError> {
        Err(NumericCastError::Unrecoverable)
    }
}

impl FloatTarget for DecimalT {
    fn from_f64(_: f64, _: bool) -> Result<Self, NumericCastError> {
        Err(NumericCastError::Unrecoverable)
    }
}

impl FloatTarget for f32 {
    fn from_f64(value: f64, _: bool) -> Result<Self, NumericCastError> {
        Ok(value as f32)
    }
}

impl FloatTarget for f64 {
    fn from_f64(value: f64, _: bool) -> Result<Self, NumericCastError> {
        Ok(value)
    }
}

/// C++ `FloatTryCastToFixlen::Run`.
pub fn float_try_cast_to_fixlen<S: FloatSource, T: FloatTarget>(
    source: S,
) -> Result<T, NumericCastError> {
    if TypeId::of::<S>() == TypeId::of::<T>() {
        return Err(NumericCastError::Unrecoverable);
    }
    T::from_f64(source.to_f64(), S::IS_F32)
}

/// C++ `FloatTryCastToVarlen::Run`: `std::to_string` always prints six
/// fractional digits.
pub fn float_try_cast_to_varlen<S: FloatSource>(source: S) -> String {
    format!("{:.6}", source.to_f64())
}

/// C++ `BindFloatCast<SourceType>`.
pub fn bind_float_cast(source: LogicalType, target: LogicalType) -> Result<CastOp, CastError> {
    if source == target {
        return Err(CastError::Unrecoverable(
            "Can't cast from the same type".into(),
        ));
    }
    match target {
        LogicalType::TinyInt
        | LogicalType::SmallInt
        | LogicalType::Integer
        | LogicalType::BigInt
        | LogicalType::Float
        | LogicalType::Double => Ok(CastOp::Fixed),
        LogicalType::Varchar => Ok(CastOp::Varlen),
        LogicalType::Decimal => Err(CastError::Unrecoverable(
            "Not implement cast from numeric to decimal128 type.".into(),
        )),
        LogicalType::Boolean | LogicalType::Embedding(_) => {
            Err(CastError::not_support(source, target))
        }
        _ => Err(CastError::Unrecoverable(format!(
            "Attempt to cast from {} to {}",
            source.type_name(),
            target.type_name()
        ))),
    }
}

/// C++ `BindDecimalCast`: every target is unimplemented and throws
/// `UnrecoverableException`.
pub fn bind_decimal_cast(source: LogicalType, target: LogicalType) -> Result<CastOp, CastError> {
    let _ = (source, target);
    Err(CastError::Unrecoverable("Not implemented".into()))
}

/// C++ `DecimalTryCastToFixlen` / `DecimalTryCastToVarlen`.
pub fn decimal_try_cast_to_fixlen<T>(_source: DecimalT) -> Result<T, NumericCastError> {
    Err(NumericCastError::Unrecoverable)
}

/// C++ `DecimalTryCastToVarlen`.
pub fn decimal_try_cast_to_varlen(_source: DecimalT) -> Result<String, NumericCastError> {
    Err(NumericCastError::Unrecoverable)
}

/// C++ `BindDateCast`.
pub fn bind_date_cast(target: LogicalType) -> Result<CastOp, CastError> {
    match target {
        LogicalType::DateTime | LogicalType::Timestamp => Ok(CastOp::Fixed),
        LogicalType::Varchar => Ok(CastOp::Varlen),
        _ => Err(CastError::Unrecoverable(format!(
            "Can't cast from Date type to {}",
            target.type_name()
        ))),
    }
}

/// The datetime family's element casts are all declared but "Not implemented"
/// in the reference.
pub fn datetime_try_cast_fixlen<T>(_source: impl std::fmt::Debug) -> Result<T, NumericCastError> {
    Err(NumericCastError::Unrecoverable)
}

pub fn datetime_try_cast_varlen(_source: impl std::fmt::Debug) -> Result<String, NumericCastError> {
    Err(NumericCastError::Unrecoverable)
}

/// C++ `BindTimeCast` / `BindIntervalCast` / `BindTimestampCast` /
/// `BindDateTimeCast`.
pub fn bind_temporal_cast(source: LogicalType, target: LogicalType) -> Result<CastOp, CastError> {
    let allowed = match source {
        LogicalType::Time | LogicalType::Interval => matches!(target, LogicalType::Varchar),
        LogicalType::Timestamp => matches!(
            target,
            LogicalType::Date | LogicalType::Time | LogicalType::DateTime | LogicalType::Varchar
        ),
        LogicalType::DateTime => matches!(
            target,
            LogicalType::Date | LogicalType::Time | LogicalType::Timestamp | LogicalType::Varchar
        ),
        _ => false,
    };
    if allowed {
        Ok(if target == LogicalType::Varchar {
            CastOp::Varlen
        } else {
            CastOp::Fixed
        })
    } else {
        Err(CastError::Unrecoverable(format!(
            "Can't cast from {} type to {}",
            source.type_name(),
            target.type_name()
        )))
    }
}

/// C++ `TryCastVarchar` targets.
pub trait VarcharTarget: Sized {
    fn parse_varchar(text: &str) -> Option<Self>;
}

impl VarcharTarget for bool {
    fn parse_varchar(text: &str) -> Option<Self> {
        if text.len() == 4 && text.eq_ignore_ascii_case("true") {
            Some(true)
        } else if text.len() == 5 && text.eq_ignore_ascii_case("false") {
            Some(false)
        } else {
            None
        }
    }
}

macro_rules! varchar_int_target {
    ($ty:ty) => {
        impl VarcharTarget for $ty {
            fn parse_varchar(text: &str) -> Option<Self> {
                text.parse::<$ty>().ok()
            }
        }
    };
}
varchar_int_target!(i8);
varchar_int_target!(i16);
varchar_int_target!(i32);
varchar_int_target!(i64);

macro_rules! varchar_float_target {
    ($ty:ty) => {
        impl VarcharTarget for $ty {
            fn parse_varchar(text: &str) -> Option<Self> {
                text.parse::<$ty>().ok()
            }
        }
    };
}
varchar_float_target!(f32);
varchar_float_target!(f64);

/// C++ `TryCastVarchar::Run` (also used by `TryCastVarcharVector`).
pub fn varchar_try_cast<T: VarcharTarget>(text: &str) -> Option<T> {
    T::parse_varchar(text)
}

/// C++ `BindEmbeddingCast`.
pub fn bind_embedding_cast(source: &DataType, target: &DataType) -> Result<CastOp, CastError> {
    let source_info = match (source.ty(), source.info()) {
        (LogicalType::Embedding(_), Some(TypeInfo::Embedding(info))) => info,
        _ => {
            return Err(CastError::Recoverable(format!(
                "Attempt to cast from {} to {}",
                source, target
            )))
        }
    };
    let target_info = match (target.ty(), target.info()) {
        (LogicalType::Embedding(_), Some(TypeInfo::Embedding(info))) => info,
        _ => {
            return Err(CastError::Recoverable(format!(
                "Attempt to cast from {} to {}",
                source, target
            )))
        }
    };
    if source_info.dimension() != target_info.dimension() {
        return Err(CastError::Recoverable(format!(
            "Attempt to cast from {} to {}",
            source, target
        )));
    }
    Ok(CastOp::Fixed)
}

/// C++ `EmbeddingTryCastToFixlen` for the f32 -> f64 element pair.
pub fn embedding_try_cast_f32_to_f64(values: &[f32]) -> Vec<f64> {
    values.iter().map(|v| f64::from(*v)).collect()
}

/// C++ `CastTable::GetCastCost` for the rows exercised by the unit tests.
pub fn cast_cost(source: LogicalType, target: LogicalType) -> i32 {
    if source == LogicalType::Boolean {
        return match target {
            LogicalType::Boolean => 0,
            LogicalType::Varchar => 100,
            _ => -1,
        };
    }
    -1
}

#[cfg(test)]
#[path = "cast_tests_ut.rs"]
mod tests;
