//! Functions for binding rune values to CQL parameters

use super::cass_error::{CassError, CassErrorKind};
use crate::scripting::rune_fmt::fmt_rune_value;
use crate::scripting::rune_uuid::Uuid;
use chrono::{NaiveDate, NaiveTime};
use once_cell::sync::Lazy;
use regex::Regex;
use rune::runtime::{Object, OwnedTuple, Vec as RuneVec};
use rune::{ToValue, Value};
use scylla::_macro_internal::ColumnType;
use scylla::frame::response::result::{CollectionType, ColumnSpec, NativeType};
use scylla::serialize::row::{RowSerializationContext, SerializeRow};
use scylla::serialize::value::SerializeValue;
use scylla::serialize::writers::RowWriter;
use scylla::serialize::SerializationError;
use scylla::value::{CqlDate, CqlDuration, CqlTime, CqlTimeuuid, CqlValue, CqlVarint};
use std::collections::HashMap;
use std::net::IpAddr;
use std::str::FromStr;

use itertools::*;

/// RuneQueryParams is a wrapper-type for the optional rune `Value` that implements `SerializeRow`,
/// allowing direct serialization without constructing an intermediate `Vec<Option<CqlValue>>`.
pub struct RuneQueryParams<'a> {
    value: Option<&'a Value>,
}

impl<'a> RuneQueryParams<'a> {
    pub fn new(value: Option<&'a Value>) -> Self {
        Self { value }
    }
}

impl SerializeRow for RuneQueryParams<'_> {
    fn serialize(
        &self,
        ctx: &RowSerializationContext<'_>,
        writer: &mut RowWriter<'_>,
    ) -> Result<(), SerializationError> {
        let columns = ctx.columns();
        match self.value {
            None => {
                // No params provided — verify nothing is expected
                if !columns.is_empty() {
                    return Err(SerializationError::new(CassError(
                        CassErrorKind::InvalidNumberOfQueryParams,
                    )));
                }
                Ok(())
            }
            Some(value) => serialize_rune_params(value, columns, writer),
        }
    }

    fn is_empty(&self) -> bool {
        self.value.is_none()
    }
}

fn serialize_rune_params(
    value: &Value,
    columns: &[ColumnSpec<'_>],
    writer: &mut RowWriter<'_>,
) -> Result<(), SerializationError> {
    if let Ok(tuple) = value.borrow_ref::<OwnedTuple>() {
        if tuple.len() != columns.len() {
            return Err(SerializationError::new(CassError(
                CassErrorKind::InvalidNumberOfQueryParams,
            )));
        }
        for (v, col) in tuple.iter().zip(columns) {
            serialize_rune_cell(v, col.typ(), writer)?;
        }
        return Ok(());
    }
    if let Ok(vec) = value.borrow_ref::<RuneVec>() {
        for (v, col) in vec.iter().zip(columns) {
            serialize_rune_cell(v, col.typ(), writer)?;
        }
        return Ok(());
    }
    if let Ok(obj) = value.borrow_ref::<Object>() {
        for col in columns {
            serialize_named_field(obj.get(col.name()), col.typ(), writer)?;
        }
        return Ok(());
    }
    // Handle struct types (rune typed structs)
    if let Ok(rune::runtime::TypeValue::Struct(s)) = value.as_type_value() {
        for col in columns {
            serialize_named_field(s.get(col.name()), col.typ(), writer)?;
        }
        return Ok(());
    }
    Err(SerializationError::new(CassError(
        CassErrorKind::InvalidQueryParamsObject(value.type_info()),
    )))
}

/// Serializes one named parameter; a missing key binds as an empty value.
fn serialize_named_field(
    v: Option<&Value>,
    typ: &ColumnType,
    writer: &mut RowWriter<'_>,
) -> Result<(), SerializationError> {
    match v {
        Some(v) => serialize_rune_cell(v, typ, writer),
        None => {
            Some(CqlValue::Empty)
                .serialize(typ, writer.make_cell_writer())
                .map_err(SerializationError::new)?;
            Ok(())
        }
    }
}

/// Serializes a single rune value as a CQL cell.
fn serialize_rune_cell(
    v: &Value,
    typ: &ColumnType,
    writer: &mut RowWriter<'_>,
) -> Result<(), SerializationError> {
    // A byte string bound to a float vector column is written straight to
    // the cell (packed little-endian in, wire byte order out), without
    // materializing per-element values. Nested occurrences (e.g. inside a
    // list column) take the to_scylla_value path below instead.
    if let Ok(b) = v.borrow_ref::<rune::runtime::Bytes>() {
        if let ColumnType::Vector {
            typ: elem_typ,
            dimensions,
            ..
        } = typ
        {
            if matches!(elem_typ.as_ref(), ColumnType::Native(NativeType::Float)) {
                check_packed_float_len(b.len(), *dimensions as usize, typ)
                    .map_err(|e| SerializationError::new(*e))?;
                let mut payload = Vec::with_capacity(b.len());
                for chunk in b.chunks_exact(4) {
                    payload.extend_from_slice(&[chunk[3], chunk[2], chunk[1], chunk[0]]);
                }
                writer
                    .make_cell_writer()
                    .set_value(&payload)
                    .map_err(SerializationError::new)?;
                return Ok(());
            }
        }
    }
    let cql_val = to_scylla_value(v, typ).map_err(|e| SerializationError::new(*e))?;
    cql_val
        .serialize(typ, writer.make_cell_writer())
        .map_err(SerializationError::new)?;
    Ok(())
}

static DURATION_REGEX: Lazy<Regex> = Lazy::new(|| {
    Regex::new(concat!(
        r"(?P<years>\d+)y|",
        r"(?P<months>\d+)mo|",
        r"(?P<weeks>\d+)w|",
        r"(?P<days>\d+)d|",
        r"(?P<hours>\d+)h|",
        r"(?P<seconds>\d+)s|",
        r"(?P<millis>\d+)ms|",
        r"(?P<micros>\d+)us|",
        r"(?P<nanoseconds>\d+)ns|",
        r"(?P<minutes>\d+)m|", // must be after 'mo' and 'ms' matchers
        r"(?P<invalid>.+)",    // must be last, used for all incorrect matches
    ))
    .unwrap()
});

fn to_scylla_value(v: &Value, typ: &ColumnType) -> Result<Option<CqlValue>, Box<CassError>> {
    // Option (must be checked before inline types)
    if let Ok(opt) = v.borrow_ref::<Option<Value>>() {
        return match opt.as_ref() {
            Some(inner) => to_scylla_value(inner, typ),
            None => Ok(None),
        };
    }

    // Bool
    if let Ok(b) = v.as_bool() {
        return match typ {
            ColumnType::Native(NativeType::Boolean) => Ok(Some(CqlValue::Boolean(b))),
            _ => type_mismatch(v, typ),
        };
    }

    // Unsigned integer (u64) — byte literals and other unsigned values
    if let Ok(u) = v.as_unsigned() {
        return match typ {
            ColumnType::Native(NativeType::TinyInt) => Ok(Some(CqlValue::TinyInt(u as i8))),
            ColumnType::Native(NativeType::SmallInt) => Ok(Some(CqlValue::SmallInt(u as i16))),
            ColumnType::Native(NativeType::Int) => Ok(Some(CqlValue::Int(u as i32))),
            ColumnType::Native(NativeType::BigInt) => Ok(Some(CqlValue::BigInt(u as i64))),
            _ => type_mismatch(v, typ),
        };
    }

    // Signed integer (i64)
    if let Ok(i) = v.as_signed() {
        return match typ {
            ColumnType::Native(NativeType::TinyInt) => {
                convert_int(i, NativeType::TinyInt, CqlValue::TinyInt)
            }
            ColumnType::Native(NativeType::SmallInt) => {
                convert_int(i, NativeType::SmallInt, CqlValue::SmallInt)
            }
            ColumnType::Native(NativeType::Int) => convert_int(i, NativeType::Int, CqlValue::Int),
            ColumnType::Native(NativeType::BigInt) => Ok(Some(CqlValue::BigInt(i))),
            ColumnType::Native(NativeType::Counter) => {
                Ok(Some(CqlValue::Counter(scylla::value::Counter(i))))
            }
            ColumnType::Native(NativeType::Timestamp) => {
                Ok(Some(CqlValue::Timestamp(scylla::value::CqlTimestamp(i))))
            }
            ColumnType::Native(NativeType::Date) => match i.try_into() {
                Ok(date) => Ok(Some(CqlValue::Date(CqlDate(date)))),
                Err(_) => Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                    fmt_rune_value(v),
                    "NativeType::Date".to_string(),
                    Some("Invalid date value".to_string()),
                )))),
            },
            ColumnType::Native(NativeType::Time) => Ok(Some(CqlValue::Time(CqlTime(i)))),
            ColumnType::Native(NativeType::Varint) => Ok(Some(CqlValue::Varint(
                CqlVarint::from_signed_bytes_be(i.to_be_bytes().to_vec()),
            ))),
            ColumnType::Native(NativeType::Decimal) => Ok(Some(CqlValue::Decimal(
                scylla::value::CqlDecimal::from_signed_be_bytes_and_exponent(
                    i.to_be_bytes().to_vec(),
                    0,
                ),
            ))),
            _ => type_mismatch(v, typ),
        };
    }

    // Float (f64)
    if let Ok(f) = v.as_float() {
        return match typ {
            ColumnType::Native(NativeType::Float) => Ok(Some(CqlValue::Float(f as f32))),
            ColumnType::Native(NativeType::Double) => Ok(Some(CqlValue::Double(f))),
            ColumnType::Native(NativeType::Decimal) => {
                let decimal = rust_decimal::Decimal::from_f64_retain(f).unwrap();
                Ok(Some(CqlValue::Decimal(
                    scylla::value::CqlDecimal::from_signed_be_bytes_and_exponent(
                        decimal.mantissa().to_be_bytes().to_vec(),
                        decimal.scale().try_into().unwrap(),
                    ),
                )))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // String
    if let Ok(s) = v.borrow_ref::<rune::alloc::String>() {
        return match typ {
            ColumnType::Native(NativeType::Date) => {
                let naive_date =
                    NaiveDate::parse_from_str(s.as_str(), "%Y-%m-%d").map_err(|e| {
                        CassError(CassErrorKind::QueryParamConversion(
                            fmt_rune_value(v),
                            "NativeType::Date".to_string(),
                            Some(format!("{e}")),
                        ))
                    })?;
                Ok(Some(CqlValue::Date(CqlDate::from(naive_date))))
            }
            ColumnType::Native(NativeType::Time) => {
                let mut time_format = "%H:%M:%S".to_string();
                if s.as_str().contains('.') {
                    time_format = format!("{time_format}.%f");
                }
                let naive_time =
                    NaiveTime::parse_from_str(s.as_str(), &time_format).map_err(|e| {
                        Box::new(CassError(CassErrorKind::QueryParamConversion(
                            fmt_rune_value(v),
                            "NativeType::Time".to_string(),
                            Some(format!("{e}")),
                        )))
                    })?;
                Ok(Some(CqlValue::Time(CqlTime::try_from(naive_time)?)))
            }
            ColumnType::Native(NativeType::Duration) => {
                // TODO: add support for the following 'ISO 8601' format variants:
                // - ISO 8601 format: P[n]Y[n]M[n]DT[n]H[n]M[n]S or P[n]W
                // - ISO 8601 alternative format: P[YYYY]-[MM]-[DD]T[hh]:[mm]:[ss]
                // See: https://opensource.docs.scylladb.com/stable/cql/types.html#working-with-durations
                let duration_str = s.as_str();
                if duration_str.is_empty() {
                    return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                        fmt_rune_value(v),
                        "NativeType::Duration".to_string(),
                        Some("Duration cannot be empty".to_string()),
                    ))));
                }
                // NOTE: we parse the duration explicitly because of the 'CqlDuration' type specifics.
                // It stores only months, days and nanoseconds.
                // So, we do not translate days to months and hours to days because those are ambiguous
                let (mut months, mut days, mut nanoseconds) = (0, 0, 0);
                let mut matches_counter = HashMap::from([
                    ("y", 0),
                    ("mo", 0),
                    ("w", 0),
                    ("d", 0),
                    ("h", 0),
                    ("m", 0),
                    ("s", 0),
                    ("ms", 0),
                    ("us", 0),
                    ("ns", 0),
                ]);
                for cap in DURATION_REGEX.captures_iter(duration_str) {
                    if let Some(m) = cap.name("years") {
                        months += m.as_str().parse::<i32>().unwrap() * 12;
                        *matches_counter.entry("y").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("months") {
                        months += m.as_str().parse::<i32>().unwrap();
                        *matches_counter.entry("mo").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("weeks") {
                        days += m.as_str().parse::<i32>().unwrap() * 7;
                        *matches_counter.entry("w").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("days") {
                        days += m.as_str().parse::<i32>().unwrap();
                        *matches_counter.entry("d").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("hours") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap() * 3_600_000_000_000;
                        *matches_counter.entry("h").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("minutes") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap() * 60_000_000_000;
                        *matches_counter.entry("m").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("seconds") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap() * 1_000_000_000;
                        *matches_counter.entry("s").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("millis") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap() * 1_000_000;
                        *matches_counter.entry("ms").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("micros") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap() * 1_000;
                        *matches_counter.entry("us").or_insert(1) += 1;
                    } else if let Some(m) = cap.name("nanoseconds") {
                        nanoseconds += m.as_str().parse::<i64>().unwrap();
                        *matches_counter.entry("ns").or_insert(1) += 1;
                    } else if cap.name("invalid").is_some() {
                        return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                            fmt_rune_value(v),
                            "NativeType::Duration".to_string(),
                            Some("Got invalid duration value".to_string()),
                        ))));
                    }
                }
                if matches_counter.values().all(|&v| v == 0) {
                    return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                        fmt_rune_value(v),
                        "NativeType::Duration".to_string(),
                        Some("None time units were found".to_string()),
                    ))));
                }
                let duplicated_units: Vec<&str> = matches_counter
                    .iter()
                    .filter(|&(_, &count)| count > 1)
                    .map(|(&unit, _)| unit)
                    .collect();
                if !duplicated_units.is_empty() {
                    return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                        fmt_rune_value(v),
                        "NativeType::Duration".to_string(),
                        Some(format!(
                            "Got multiple matches for time unit(s): {}",
                            duplicated_units.join(", ")
                        )),
                    ))));
                }
                Ok(Some(CqlValue::Duration(CqlDuration {
                    months,
                    days,
                    nanoseconds,
                })))
            }
            ColumnType::Native(NativeType::Varint) => {
                if !s.as_str().chars().all(|c| c.is_ascii_digit()) {
                    return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                        fmt_rune_value(v),
                        "NativeType::Varint".to_string(),
                        Some("Input contains non-digit characters".to_string()),
                    ))));
                }
                let byte_vector: Vec<u8> = s
                    .as_str()
                    .chars()
                    .map(|c| c.to_digit(10).expect("Invalid digit") as u8)
                    .collect();
                Ok(Some(CqlValue::Varint(
                    scylla::value::CqlVarint::from_signed_bytes_be(byte_vector),
                )))
            }
            ColumnType::Native(NativeType::Timeuuid) => match CqlTimeuuid::from_str(s.as_str()) {
                Ok(timeuuid) => Ok(Some(CqlValue::Timeuuid(timeuuid))),
                Err(e) => Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                    fmt_rune_value(v),
                    "NativeType::Timeuuid".to_string(),
                    Some(format!("{e}")),
                )))),
            },
            ColumnType::Native(NativeType::Text) | ColumnType::Native(NativeType::Ascii) => {
                Ok(Some(CqlValue::Text(s.as_str().to_string())))
            }
            ColumnType::Native(NativeType::Inet) => match IpAddr::from_str(s.as_str()) {
                Ok(ipaddr) => Ok(Some(CqlValue::Inet(ipaddr))),
                Err(e) => Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                    fmt_rune_value(v),
                    "NativeType::Inet".to_string(),
                    Some(format!("{e}")),
                )))),
            },
            ColumnType::Native(NativeType::Decimal) => {
                let decimal = rust_decimal::Decimal::from_str_exact(s.as_str()).unwrap();
                Ok(Some(CqlValue::Decimal(
                    scylla::value::CqlDecimal::from_signed_be_bytes_and_exponent(
                        decimal.mantissa().to_be_bytes().to_vec(),
                        decimal.scale().try_into().unwrap(),
                    ),
                )))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // Bytes (rune::runtime::Bytes)
    if let Ok(b) = v.borrow_ref::<rune::runtime::Bytes>() {
        // A list, set, tuple or non-float vector column takes the bytes as integers,
        // one per element, the way it took the byte list that 'blob' returned before.
        let as_byte_list = || {
            let vec = crate::scripting::bytes_compat::to_rune_vec(b.as_slice())
                .into_result()
                .map_err(|e| {
                    Box::new(CassError(CassErrorKind::Error(format!(
                        "Failed to convert bytes to a list: {e}"
                    ))))
                })?;
            to_scylla_value(&vec, typ)
        };
        return match typ {
            ColumnType::Native(NativeType::Blob) => Ok(Some(CqlValue::Blob(b.to_vec()))),
            // Fallback for byte strings that reach a float vector column
            // nested inside another value (e.g. an element of a list column):
            // decodes to per-element values for the driver. Top-level binds
            // take the direct-to-cell fast path in serialize_rune_cell.
            ColumnType::Vector {
                typ: elem_typ,
                dimensions,
                ..
            } => match elem_typ.as_ref() {
                // Packed little-endian f32, four bytes per element.
                ColumnType::Native(NativeType::Float) => {
                    check_packed_float_len(b.len(), *dimensions as usize, typ)?;
                    let elements = b
                        .chunks_exact(4)
                        .map(|c| CqlValue::Float(f32::from_le_bytes(c.try_into().unwrap())))
                        .collect();
                    Ok(Some(CqlValue::Vector(elements)))
                }
                ColumnType::Native(
                    NativeType::TinyInt
                    | NativeType::SmallInt
                    | NativeType::Int
                    | NativeType::BigInt,
                ) => as_byte_list(),
                // No element of another type takes a byte, so say what the bytes
                // can be bound to instead of failing on the first element.
                _ => Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                    format!("byte string of {} bytes", b.len()),
                    format!("{typ:?}"),
                    Some(format!(
                        "vector columns with {elem_typ:?} elements do not accept byte \
                         strings: float vectors take packed little-endian f32, \
                         integer vectors take one byte per element"
                    )),
                )))),
            },
            ColumnType::Collection {
                typ: CollectionType::List(_) | CollectionType::Set(_),
                ..
            }
            | ColumnType::Tuple(_) => as_byte_list(),
            _ => type_mismatch(v, typ),
        };
    }

    // Vec (rune::runtime::Vec)
    if let Ok(vec) = v.borrow_ref::<RuneVec>() {
        return match typ {
            ColumnType::Native(NativeType::Blob) => {
                let byte_vec: Vec<u8> = vec.iter().map(to_blob_byte).try_collect()?;
                Ok(Some(CqlValue::Blob(byte_vec)))
            }
            ColumnType::Tuple(tuple) => {
                // More elements than tuple fields would index past the field types
                if vec.len() > tuple.len() {
                    return type_mismatch(v, typ);
                }
                let mut elements = Vec::with_capacity(vec.len());
                for (i, current_element) in vec.iter().enumerate() {
                    elements.push(to_scylla_value(current_element, &tuple[i])?);
                }
                Ok(Some(CqlValue::Tuple(elements)))
            }
            ColumnType::Vector { typ: elem_typ, .. } => {
                let elements = vec
                    .iter()
                    .map(|v| {
                        to_scylla_value(v, elem_typ).and_then(|opt| {
                            opt.ok_or_else(|| {
                                Box::new(CassError(CassErrorKind::QueryParamConversion(
                                    fmt_rune_value(v),
                                    "ColumnType::Vector".to_string(),
                                    None,
                                )))
                            })
                        })
                    })
                    .try_collect()?;
                Ok(Some(CqlValue::Vector(elements)))
            }
            ColumnType::Collection {
                typ: CollectionType::List(elt),
                ..
            } => {
                let elements = vec
                    .iter()
                    .map(|v| {
                        to_scylla_value(v, elt).and_then(|opt| {
                            opt.ok_or_else(|| {
                                Box::new(CassError(CassErrorKind::QueryParamConversion(
                                    fmt_rune_value(v),
                                    "CollectionType::List".to_string(),
                                    None,
                                )))
                            })
                        })
                    })
                    .try_collect()?;
                Ok(Some(CqlValue::List(elements)))
            }
            ColumnType::Collection {
                typ: CollectionType::Set(elt),
                ..
            } => {
                let elements = vec
                    .iter()
                    .map(|v| {
                        to_scylla_value(v, elt).and_then(|opt| {
                            opt.ok_or_else(|| {
                                Box::new(CassError(CassErrorKind::QueryParamConversion(
                                    fmt_rune_value(v),
                                    "CollectionType::Set".to_string(),
                                    None,
                                )))
                            })
                        })
                    })
                    .try_collect()?;
                Ok(Some(CqlValue::Set(elements)))
            }
            ColumnType::Collection {
                typ: CollectionType::Map(key_elt, value_elt),
                ..
            } => {
                let mut map_vec = Vec::with_capacity(vec.len());
                for item in vec.iter() {
                    if let Ok(tuple) = item.borrow_ref::<OwnedTuple>() {
                        if tuple.len() == 2 {
                            let key = to_map_element(tuple.first().unwrap(), key_elt)?;
                            let value = to_map_element(tuple.get(1).unwrap(), value_elt)?;
                            map_vec.push((key, value));
                        } else {
                            return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                                fmt_rune_value(item),
                                "CollectionType::Map".to_string(),
                                None,
                            ))));
                        }
                    } else {
                        return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
                            fmt_rune_value(item),
                            "CollectionType::Map".to_string(),
                            None,
                        ))));
                    }
                }
                Ok(Some(CqlValue::Map(map_vec)))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // OwnedTuple
    if let Ok(tuple) = v.borrow_ref::<OwnedTuple>() {
        return match typ {
            ColumnType::Tuple(types) => {
                // More elements than tuple fields would index past the field types
                if tuple.len() > types.len() {
                    return type_mismatch(v, typ);
                }
                let mut elements = Vec::with_capacity(tuple.len());
                for (i, current_element) in tuple.iter().enumerate() {
                    elements.push(to_scylla_value(current_element, &types[i])?);
                }
                Ok(Some(CqlValue::Tuple(elements)))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // Object
    if let Ok(obj) = v.borrow_ref::<Object>() {
        return match typ {
            ColumnType::Collection {
                typ: CollectionType::Map(key_elt, value_elt),
                ..
            } => {
                let mut map_vec = Vec::with_capacity(obj.keys().len());
                for (k, val) in obj.iter() {
                    let key = String::from(k.as_str());
                    let key = to_map_element(&key.to_value().unwrap(), key_elt)?;
                    let value = to_map_element(val, value_elt)?;
                    map_vec.push((key, value));
                }
                Ok(Some(CqlValue::Map(map_vec)))
            }
            ColumnType::UserDefinedType { definition, .. } => {
                let field_types: Vec<(String, ColumnType)> = definition
                    .field_types
                    .iter()
                    .map(|(name, typ)| (name.to_string(), typ.clone()))
                    .collect();
                let fields = read_fields(|s| obj.get(s), &field_types)?;
                Ok(Some(CqlValue::UserDefinedType {
                    name: definition.name.to_string(),
                    keyspace: definition.keyspace.to_string(),
                    fields,
                }))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // Struct (rune typed struct)
    if let Ok(rune::runtime::TypeValue::Struct(s)) = v.as_type_value() {
        return match typ {
            ColumnType::UserDefinedType { definition, .. } => {
                let field_types: Vec<(String, ColumnType)> = definition
                    .field_types
                    .iter()
                    .map(|(name, typ)| (name.to_string(), typ.clone()))
                    .collect();
                let fields = read_fields(|name| s.get(name), &field_types)?;
                Ok(Some(CqlValue::UserDefinedType {
                    name: definition.name.to_string(),
                    keyspace: definition.keyspace.to_string(),
                    fields,
                }))
            }
            _ => type_mismatch(v, typ),
        };
    }

    // UUID (custom Rune Any type)
    if let Ok(uuid) = v.borrow_ref::<Uuid>() {
        return match typ {
            ColumnType::Native(NativeType::Uuid) => Ok(Some(CqlValue::Uuid(uuid.0))),
            _ => type_mismatch(v, typ),
        };
    }

    type_mismatch(v, typ)
}

/// Validates that a byte string of `len` bytes exactly fits a float vector
/// of `dimensions` elements.
fn check_packed_float_len(
    len: usize,
    dimensions: usize,
    typ: &ColumnType,
) -> Result<(), Box<CassError>> {
    let expected = dimensions * 4;
    if len != expected {
        return Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
            format!("byte string of {len} bytes"),
            format!("{typ:?}"),
            Some(format!(
                "a float vector of {dimensions} dimensions needs exactly \
                 {expected} bytes of packed little-endian f32"
            )),
        ))));
    }
    Ok(())
}

/// Converts an element of a list bound to a blob column: an integer of the byte range.
fn to_blob_byte(v: &Value) -> Result<u8, Box<CassError>> {
    let byte = match (v.as_unsigned(), v.as_signed()) {
        (Ok(u), _) => u8::try_from(u).ok(),
        (_, Ok(i)) => u8::try_from(i).ok(),
        _ => None,
    };
    byte.ok_or_else(|| {
        Box::new(CassError(CassErrorKind::QueryParamConversion(
            fmt_rune_value(v),
            "NativeType::Blob".to_string(),
            Some("a list bound to a blob column takes integers in 0..=255".to_string()),
        )))
    })
}

/// Converts a key or a value of a map. A map holds no nulls, so `None` is an error.
fn to_map_element(v: &Value, typ: &ColumnType) -> Result<CqlValue, Box<CassError>> {
    to_scylla_value(v, typ)?.ok_or_else(|| {
        Box::new(CassError(CassErrorKind::QueryParamConversion(
            fmt_rune_value(v),
            "CollectionType::Map".to_string(),
            None,
        )))
    })
}

fn type_mismatch(v: &Value, typ: &ColumnType) -> Result<Option<CqlValue>, Box<CassError>> {
    Err(Box::new(CassError(CassErrorKind::QueryParamConversion(
        fmt_rune_value(v),
        format!("{typ:?}").to_string(),
        None,
    ))))
}

fn convert_int<T: TryFrom<i64>, R>(
    value: i64,
    typ: NativeType,
    f: impl Fn(T) -> R,
) -> Result<Option<R>, Box<CassError>> {
    let converted = value.try_into().map_err(|_| {
        Box::new(CassError(CassErrorKind::ValueOutOfRange(
            value.to_string(),
            format!("{typ:?}").to_string(),
        )))
    })?;
    Ok(Some(f(converted)))
}

fn read_fields<'a, 'b>(
    get_value: impl Fn(&str) -> Option<&'a Value>,
    fields: &[(String, ColumnType)],
) -> Result<Vec<(String, Option<CqlValue>)>, Box<CassError>> {
    let mut values = Vec::with_capacity(fields.len());
    for (field_name, field_type) in fields {
        if let Some(value) = get_value(field_name) {
            let value = to_scylla_value(value, field_type)?;
            values.push((field_name.to_string(), value))
        };
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    use rstest::rstest;
    use rune::alloc::String as RuneString;
    use rune::runtime::{Object, Vec as RuneVec};
    use scylla::frame::response::result::TableSpec;
    use scylla::serialize::row::RowSerializationContext;
    use scylla::serialize::writers::RowWriter;

    const NS_MULT: i64 = 1_000_000_000;

    // ── helpers ──────────────────────────────────────────────────────

    fn rune_string(s: &str) -> Value {
        Value::new(RuneString::try_from(s).unwrap()).unwrap()
    }

    fn rune_int(i: i64) -> Value {
        Value::from(i)
    }

    fn rune_float(f: f64) -> Value {
        Value::from(f)
    }

    fn rune_bool(b: bool) -> Value {
        Value::from(b)
    }

    fn rune_vec(items: Vec<Value>) -> Value {
        let mut v = RuneVec::new();
        for item in items {
            v.push(item).unwrap();
        }
        Value::vec(v.into_inner()).unwrap()
    }

    fn rune_tuple(items: Vec<Value>) -> Value {
        let mut v = rune::alloc::vec::Vec::new();
        for item in items {
            v.try_push(item).unwrap();
        }
        Value::new(rune::runtime::OwnedTuple::try_from(v).unwrap()).unwrap()
    }

    fn rune_object(pairs: Vec<(&str, Value)>) -> Value {
        let mut obj = Object::new();
        for (k, v) in pairs {
            obj.insert(RuneString::try_from(k).unwrap(), v).unwrap();
        }
        Value::new(obj).unwrap()
    }

    fn col_spec<'a>(name: &'a str, typ: ColumnType<'a>) -> ColumnSpec<'a> {
        ColumnSpec::borrowed(name, typ, TableSpec::borrowed("ks", "tbl"))
    }

    fn do_serialize(params: &RuneQueryParams<'_>, columns: &[ColumnSpec<'_>]) -> Vec<u8> {
        let ctx = RowSerializationContext::from_specs(columns);
        let mut buf = Vec::new();
        let mut writer = RowWriter::new(&mut buf);
        params.serialize(&ctx, &mut writer).unwrap();
        buf
    }

    fn do_serialize_err(
        params: &RuneQueryParams<'_>,
        columns: &[ColumnSpec<'_>],
    ) -> SerializationError {
        let ctx = RowSerializationContext::from_specs(columns);
        let mut buf = Vec::new();
        let mut writer = RowWriter::new(&mut buf);
        params.serialize(&ctx, &mut writer).unwrap_err()
    }

    // ── to_scylla_value tests (primitives) ──────────────────────────

    #[test]
    fn test_to_scylla_value_bool() {
        let result = to_scylla_value(&rune_bool(true), &ColumnType::Native(NativeType::Boolean));
        assert_eq!(result.unwrap(), Some(CqlValue::Boolean(true)));
    }

    #[test]
    fn test_to_scylla_value_integer_types() {
        assert_eq!(
            to_scylla_value(&rune_int(42), &ColumnType::Native(NativeType::TinyInt)).unwrap(),
            Some(CqlValue::TinyInt(42))
        );
        assert_eq!(
            to_scylla_value(&rune_int(1000), &ColumnType::Native(NativeType::SmallInt)).unwrap(),
            Some(CqlValue::SmallInt(1000))
        );
        assert_eq!(
            to_scylla_value(&rune_int(100_000), &ColumnType::Native(NativeType::Int)).unwrap(),
            Some(CqlValue::Int(100_000))
        );
        assert_eq!(
            to_scylla_value(&rune_int(i64::MAX), &ColumnType::Native(NativeType::BigInt)).unwrap(),
            Some(CqlValue::BigInt(i64::MAX))
        );
    }

    #[test]
    fn test_to_scylla_value_integer_overflow() {
        let result = to_scylla_value(&rune_int(256), &ColumnType::Native(NativeType::TinyInt));
        assert!(result.is_err());
    }

    #[test]
    fn test_to_scylla_value_float_types() {
        assert_eq!(
            to_scylla_value(&rune_float(2.55), &ColumnType::Native(NativeType::Float)).unwrap(),
            Some(CqlValue::Float(2.55_f32))
        );
        assert_eq!(
            to_scylla_value(&rune_float(2.55), &ColumnType::Native(NativeType::Double)).unwrap(),
            Some(CqlValue::Double(2.55))
        );
    }

    #[test]
    fn test_to_scylla_value_text() {
        let result = to_scylla_value(&rune_string("hello"), &ColumnType::Native(NativeType::Text));
        assert_eq!(result.unwrap(), Some(CqlValue::Text("hello".to_string())));
    }

    #[test]
    fn test_to_scylla_value_ascii() {
        let result = to_scylla_value(
            &rune_string("hello"),
            &ColumnType::Native(NativeType::Ascii),
        );
        assert_eq!(result.unwrap(), Some(CqlValue::Text("hello".to_string())));
    }

    #[test]
    fn test_to_scylla_value_timestamp() {
        let result = to_scylla_value(
            &rune_int(1234567890),
            &ColumnType::Native(NativeType::Timestamp),
        );
        assert_eq!(
            result.unwrap(),
            Some(CqlValue::Timestamp(scylla::value::CqlTimestamp(1234567890)))
        );
    }

    #[test]
    fn test_to_scylla_value_counter() {
        let result = to_scylla_value(&rune_int(5), &ColumnType::Native(NativeType::Counter));
        assert_eq!(
            result.unwrap(),
            Some(CqlValue::Counter(scylla::value::Counter(5)))
        );
    }

    #[test]
    fn test_to_scylla_value_inet_v4() {
        let result = to_scylla_value(
            &rune_string("127.0.0.1"),
            &ColumnType::Native(NativeType::Inet),
        );
        assert_eq!(
            result.unwrap(),
            Some(CqlValue::Inet("127.0.0.1".parse().unwrap()))
        );
    }

    #[test]
    fn test_to_scylla_value_inet_v6() {
        let result = to_scylla_value(&rune_string("::1"), &ColumnType::Native(NativeType::Inet));
        assert_eq!(
            result.unwrap(),
            Some(CqlValue::Inet("::1".parse().unwrap()))
        );
    }

    #[test]
    fn test_to_scylla_value_inet_invalid() {
        let result = to_scylla_value(
            &rune_string("not-an-ip"),
            &ColumnType::Native(NativeType::Inet),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_to_scylla_value_date_string() {
        let result = to_scylla_value(
            &rune_string("2024-01-15"),
            &ColumnType::Native(NativeType::Date),
        );
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn test_to_scylla_value_date_invalid_string() {
        let result = to_scylla_value(
            &rune_string("not-a-date"),
            &ColumnType::Native(NativeType::Date),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_to_scylla_value_time_string() {
        let result = to_scylla_value(
            &rune_string("13:30:00"),
            &ColumnType::Native(NativeType::Time),
        );
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn test_to_scylla_value_time_string_with_fractional() {
        let result = to_scylla_value(
            &rune_string("13:30:00.123456"),
            &ColumnType::Native(NativeType::Time),
        );
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn test_to_scylla_value_timeuuid() {
        let result = to_scylla_value(
            &rune_string("550e8400-e29b-41d4-a716-446655440000"),
            &ColumnType::Native(NativeType::Timeuuid),
        );
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn test_to_scylla_value_timeuuid_invalid() {
        let result = to_scylla_value(
            &rune_string("not-a-uuid"),
            &ColumnType::Native(NativeType::Timeuuid),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_to_scylla_value_option_none() {
        let val = Value::try_from(None::<Value>).unwrap();
        let result = to_scylla_value(&val, &ColumnType::Native(NativeType::Int));
        assert_eq!(result.unwrap(), None);
    }

    #[test]
    fn test_to_scylla_value_option_some() {
        let val = Value::try_from(Some(rune_int(42))).unwrap();
        let result = to_scylla_value(&val, &ColumnType::Native(NativeType::Int));
        assert_eq!(result.unwrap(), Some(CqlValue::Int(42)));
    }

    #[test]
    fn test_to_scylla_value_type_mismatch() {
        let result = to_scylla_value(&rune_string("hello"), &ColumnType::Native(NativeType::Int));
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Cannot convert value \"hello\""), "got: {msg}");
    }

    // ── to_scylla_value tests (blob) ────────────────────────────────

    #[test]
    fn test_to_scylla_value_blob_from_rune_bytes() {
        let bytes_val = rune::to_value(vec![1u8, 2u8, 3u8]).unwrap();
        let result = to_scylla_value(&bytes_val, &ColumnType::Native(NativeType::Blob)).unwrap();
        assert_eq!(result, Some(CqlValue::Blob(vec![1u8, 2u8, 3u8])));
    }

    fn rune_bytes(bytes: &[u8]) -> Value {
        rune::to_value(rune::runtime::Bytes::try_from(bytes).unwrap()).unwrap()
    }

    #[test]
    fn test_to_scylla_value_list_and_set_from_rune_bytes() {
        let list = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Int))),
        };
        assert_eq!(
            to_scylla_value(&rune_bytes(&[1, 255]), &list).unwrap(),
            Some(CqlValue::List(vec![CqlValue::Int(1), CqlValue::Int(255)]))
        );
        let set = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::SmallInt))),
        };
        assert_eq!(
            to_scylla_value(&rune_bytes(&[1, 255]), &set).unwrap(),
            Some(CqlValue::Set(vec![
                CqlValue::SmallInt(1),
                CqlValue::SmallInt(255)
            ]))
        );
    }

    #[test]
    fn test_to_scylla_value_tuple_from_rune_bytes_wraps_like_a_byte_list() {
        let typ = ColumnType::Tuple(vec![
            ColumnType::Native(NativeType::TinyInt),
            ColumnType::Native(NativeType::TinyInt),
        ]);
        let expected = Some(CqlValue::Tuple(vec![
            Some(CqlValue::TinyInt(1)),
            Some(CqlValue::TinyInt(-1)),
        ]));
        assert_eq!(
            to_scylla_value(&rune_bytes(&[1, 255]), &typ).unwrap(),
            expected
        );
        let byte_list = rune::to_value(vec![1u8, 255u8]).unwrap();
        assert_eq!(to_scylla_value(&byte_list, &typ).unwrap(), expected);
    }

    #[test]
    fn test_to_scylla_value_too_long_tuple_is_a_type_mismatch() {
        let typ = ColumnType::Tuple(vec![
            ColumnType::Native(NativeType::Int),
            ColumnType::Native(NativeType::Int),
        ]);
        assert!(to_scylla_value(&rune_bytes(&[1, 2, 3]), &typ).is_err());
        let list = rune_vec(vec![rune_int(1), rune_int(2), rune_int(3)]);
        assert!(to_scylla_value(&list, &typ).is_err());
        let tuple = rune_tuple(vec![rune_int(1), rune_int(2), rune_int(3)]);
        assert!(to_scylla_value(&tuple, &typ).is_err());
    }

    #[test]
    fn test_to_scylla_value_rune_bytes_to_text_is_a_type_mismatch() {
        let result = to_scylla_value(&rune_bytes(&[1]), &ColumnType::Native(NativeType::Text));
        assert!(result.is_err());
    }

    // ── to_scylla_value tests (collections) ─────────────────────────

    #[test]
    fn test_to_scylla_value_list() {
        let val = rune_vec(vec![rune_int(1), rune_int(2), rune_int(3)]);
        let typ = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Int))),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::List(vec![CqlValue::Int(1), CqlValue::Int(2), CqlValue::Int(3)])
        );
    }

    #[test]
    fn test_to_scylla_value_frozen_list() {
        let val = rune_vec(vec![rune_int(1), rune_int(2)]);
        let typ = ColumnType::Collection {
            frozen: true,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Int))),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::List(vec![CqlValue::Int(1), CqlValue::Int(2)])
        );
    }

    #[test]
    fn test_to_scylla_value_set() {
        let val = rune_vec(vec![rune_string("a"), rune_string("b")]);
        let typ = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::Text))),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Set(vec![
                CqlValue::Text("a".to_string()),
                CqlValue::Text("b".to_string()),
            ])
        );
    }

    #[test]
    fn test_to_scylla_value_frozen_set() {
        let val = rune_vec(vec![rune_int(10)]);
        let typ = ColumnType::Collection {
            frozen: true,
            typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::Int))),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(result, CqlValue::Set(vec![CqlValue::Int(10)]));
    }

    #[test]
    fn test_to_scylla_value_map_from_vec_of_tuples() {
        let val = rune_vec(vec![
            rune_tuple(vec![rune_string("key1"), rune_int(1)]),
            rune_tuple(vec![rune_string("key2"), rune_int(2)]),
        ]);
        let typ = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Map(vec![
                (CqlValue::Text("key1".to_string()), CqlValue::Int(1)),
                (CqlValue::Text("key2".to_string()), CqlValue::Int(2)),
            ])
        );
    }

    #[test]
    fn test_to_scylla_value_frozen_map() {
        let val = rune_vec(vec![rune_tuple(vec![rune_int(1), rune_string("one")])]);
        let typ = ColumnType::Collection {
            frozen: true,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Int)),
                Box::new(ColumnType::Native(NativeType::Text)),
            ),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Map(vec![(CqlValue::Int(1), CqlValue::Text("one".to_string())),])
        );
    }

    #[test]
    fn test_to_scylla_value_map_from_object() {
        let val = rune_object(vec![("a", rune_int(1)), ("b", rune_int(2))]);
        let typ = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        if let CqlValue::Map(pairs) = result {
            assert_eq!(pairs.len(), 2);
        } else {
            panic!("Expected CqlValue::Map");
        }
    }

    fn rune_none() -> Value {
        rune::to_value(None::<i64>).unwrap()
    }

    #[test]
    fn test_to_scylla_value_blob_from_list_with_a_non_byte_element_is_an_error() {
        let typ = ColumnType::Native(NativeType::Blob);
        for element in [
            rune_string("a"),
            rune_float(1.0),
            rune_none(),
            rune_int(-1),
            rune_int(256),
        ] {
            let val = rune_vec(vec![rune_int(1), element]);
            assert!(to_scylla_value(&val, &typ).is_err());
        }
        // Integers of the byte range bind, signed and unsigned
        let val = rune_vec(vec![rune_int(0), rune_int(255), Value::from(7u8)]);
        assert_eq!(
            to_scylla_value(&val, &typ).unwrap(),
            Some(CqlValue::Blob(vec![0, 255, 7]))
        );
    }

    #[test]
    fn test_to_scylla_value_map_with_a_none_key_or_value_is_an_error() {
        let typ = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let none_value = rune_vec(vec![rune_tuple(vec![rune_string("key"), rune_none()])]);
        assert!(to_scylla_value(&none_value, &typ).is_err());
        let none_key = rune_vec(vec![rune_tuple(vec![rune_none(), rune_int(1)])]);
        assert!(to_scylla_value(&none_key, &typ).is_err());
        let object = rune_object(vec![("key", rune_none())]);
        assert!(to_scylla_value(&object, &typ).is_err());
    }

    #[test]
    fn test_to_scylla_value_tuple() {
        let val = rune_tuple(vec![rune_int(1), rune_string("hello")]);
        let typ = ColumnType::Tuple(vec![
            ColumnType::Native(NativeType::Int),
            ColumnType::Native(NativeType::Text),
        ]);
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Tuple(vec![
                Some(CqlValue::Int(1)),
                Some(CqlValue::Text("hello".to_string())),
            ])
        );
    }

    #[test]
    fn test_to_scylla_value_vector() {
        let val = rune_vec(vec![rune_float(1.0), rune_float(2.0), rune_float(3.0)]);
        let typ = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Float)),
            dimensions: 3,
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Vector(vec![
                CqlValue::Float(1.0),
                CqlValue::Float(2.0),
                CqlValue::Float(3.0),
            ])
        );
    }

    #[test]
    fn test_to_scylla_value_vector_from_packed_bytes() {
        let mut packed = Vec::new();
        for f in [1.0f32, -2.5, 3.25] {
            packed.extend_from_slice(&f.to_le_bytes());
        }
        let val = rune::to_value(rune::runtime::Bytes::from_slice(&packed).unwrap()).unwrap();
        let typ = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Float)),
            dimensions: 3,
        };
        let result = to_scylla_value(&val, &typ).unwrap().unwrap();
        assert_eq!(
            result,
            CqlValue::Vector(vec![
                CqlValue::Float(1.0),
                CqlValue::Float(-2.5),
                CqlValue::Float(3.25),
            ])
        );
    }

    #[test]
    fn test_to_scylla_value_vector_from_packed_bytes_bad_length() {
        let val = rune::to_value(rune::runtime::Bytes::from_slice([0u8; 5]).unwrap()).unwrap();
        let typ = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Float)),
            dimensions: 1,
        };
        assert!(to_scylla_value(&val, &typ).is_err());
    }

    #[test]
    fn test_to_scylla_value_vector_from_packed_bytes_wrong_dimensions() {
        // Two floats' worth of bytes bound to a 3-dimensional vector: valid f32
        // packing but the wrong element count - must fail here, not server-side.
        let val = rune::to_value(rune::runtime::Bytes::from_slice([0u8; 8]).unwrap()).unwrap();
        let typ = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Float)),
            dimensions: 3,
        };
        assert!(to_scylla_value(&val, &typ).is_err());
    }

    #[test]
    fn test_to_scylla_value_vector_from_packed_bytes_non_float_elements() {
        // Length would be right for one double, but only float vectors take
        // packed byte strings, and only integer vectors take one byte per element.
        let val = rune::to_value(rune::runtime::Bytes::from_slice([0u8; 8]).unwrap()).unwrap();
        let typ = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Double)),
            dimensions: 1,
        };
        let err = to_scylla_value(&val, &typ).unwrap_err();
        assert!(
            err.to_string().contains("do not accept byte strings"),
            "no hint in the error: {err}"
        );
    }

    #[test]
    fn test_to_scylla_value_int_vectors_from_rune_bytes_take_a_byte_per_element() {
        let val = rune_bytes(&[1, 255]);
        let cases = [
            (
                NativeType::TinyInt,
                vec![CqlValue::TinyInt(1), CqlValue::TinyInt(-1)],
            ),
            (
                NativeType::SmallInt,
                vec![CqlValue::SmallInt(1), CqlValue::SmallInt(255)],
            ),
            (NativeType::Int, vec![CqlValue::Int(1), CqlValue::Int(255)]),
            (
                NativeType::BigInt,
                vec![CqlValue::BigInt(1), CqlValue::BigInt(255)],
            ),
        ];
        for (elem_typ, expected) in cases {
            let typ = ColumnType::Vector {
                typ: Box::new(ColumnType::Native(elem_typ)),
                dimensions: 2,
            };
            assert_eq!(
                to_scylla_value(&val, &typ).unwrap(),
                Some(CqlValue::Vector(expected))
            );
        }
    }

    // ── RuneQueryParams serialize tests ─────────────────────────────

    #[test]
    fn test_serialize_no_params_no_columns() {
        let params = RuneQueryParams::new(None);
        let cols: Vec<ColumnSpec<'_>> = vec![];
        let buf = do_serialize(&params, &cols);
        assert!(buf.is_empty());
    }

    #[test]
    fn test_serialize_no_params_with_columns_errors() {
        let params = RuneQueryParams::new(None);
        let cols = [col_spec("a", ColumnType::Native(NativeType::Int))];
        let _err = do_serialize_err(&params, &cols);
    }

    #[test]
    fn test_serialize_tuple_params() {
        let val = rune_tuple(vec![rune_int(42), rune_string("hello")]);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Text)),
        ];
        let buf = do_serialize(&params, &cols);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_serialize_tuple_wrong_count_errors() {
        let val = rune_tuple(vec![rune_int(42)]);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Text)),
        ];
        let _err = do_serialize_err(&params, &cols);
    }

    #[test]
    fn test_serialize_vec_params() {
        let val = rune_vec(vec![rune_int(1), rune_int(2)]);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Int)),
        ];
        let buf = do_serialize(&params, &cols);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_serialize_object_params() {
        let val = rune_object(vec![("a", rune_int(1)), ("b", rune_string("hello"))]);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Text)),
        ];
        let buf = do_serialize(&params, &cols);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_serialize_object_missing_field_uses_empty() {
        let val = rune_object(vec![("a", rune_int(1))]);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Text)),
        ];
        // Missing field "b" should serialize as Empty (no error)
        let buf = do_serialize(&params, &cols);
        assert!(!buf.is_empty());
    }

    #[test]
    fn test_serialize_invalid_param_type_errors() {
        let val = rune_bool(true);
        let params = RuneQueryParams::new(Some(&val));
        let cols = [col_spec("a", ColumnType::Native(NativeType::Int))];
        let _err = do_serialize_err(&params, &cols);
    }

    #[test]
    fn test_serialize_is_empty() {
        let params_none = RuneQueryParams::new(None);
        assert!(params_none.is_empty());

        let val = rune_int(1);
        let params_some = RuneQueryParams::new(Some(&val));
        assert!(!params_some.is_empty());
    }

    #[test]
    fn test_serialize_tuple_produces_same_bytes_as_native() {
        // Verify that serializing rune values produces the same bytes
        // as serializing native CqlValues for the same data
        let rune_val = rune_tuple(vec![rune_int(42), rune_bool(true)]);
        let rune_params = RuneQueryParams::new(Some(&rune_val));

        let native_vals: (i32, bool) = (42, true);

        let cols = [
            col_spec("a", ColumnType::Native(NativeType::Int)),
            col_spec("b", ColumnType::Native(NativeType::Boolean)),
        ];
        let ctx = RowSerializationContext::from_specs(&cols);

        let mut rune_buf = Vec::new();
        let mut rune_writer = RowWriter::new(&mut rune_buf);
        rune_params.serialize(&ctx, &mut rune_writer).unwrap();

        let mut native_buf = Vec::new();
        let mut native_writer = RowWriter::new(&mut native_buf);
        SerializeRow::serialize(&native_vals, &ctx, &mut native_writer).unwrap();

        assert_eq!(rune_buf, native_buf);
    }

    #[test]
    fn test_serialize_packed_bytes_same_bytes_as_value_vector() {
        // The fast path (byte string written straight to the cell) must
        // produce exactly the wire bytes of the per-element value path.
        let floats = [1.0f32, -2.5, 3.25];
        let mut packed = Vec::new();
        for f in floats {
            packed.extend_from_slice(&f.to_le_bytes());
        }
        let packed_val = rune_vec(vec![rune::to_value(
            rune::runtime::Bytes::from_slice(packed).unwrap(),
        )
        .unwrap()]);
        let value_val = rune_vec(vec![rune_vec(
            floats
                .iter()
                .map(|f| rune::to_value(*f as f64).unwrap())
                .collect(),
        )]);

        let cols = [col_spec(
            "v",
            ColumnType::Vector {
                typ: Box::new(ColumnType::Native(NativeType::Float)),
                dimensions: 3,
            },
        )];

        let packed_buf = do_serialize(&RuneQueryParams::new(Some(&packed_val)), &cols);
        let value_buf = do_serialize(&RuneQueryParams::new(Some(&value_val)), &cols);
        assert_eq!(packed_buf, value_buf);
    }

    #[test]
    fn test_serialize_packed_bytes_named_param_same_bytes_as_value_vector() {
        // Named parameters must take the same direct-to-cell path as
        // positional ones and produce identical wire bytes.
        let floats = [1.0f32, -2.5, 3.25];
        let mut packed = Vec::new();
        for f in floats {
            packed.extend_from_slice(&f.to_le_bytes());
        }
        let packed_val = rune_object(vec![(
            "v",
            rune::to_value(rune::runtime::Bytes::from_slice(packed).unwrap()).unwrap(),
        )]);
        let value_val = rune_object(vec![(
            "v",
            rune_vec(
                floats
                    .iter()
                    .map(|f| rune::to_value(*f as f64).unwrap())
                    .collect(),
            ),
        )]);

        let cols = [col_spec(
            "v",
            ColumnType::Vector {
                typ: Box::new(ColumnType::Native(NativeType::Float)),
                dimensions: 3,
            },
        )];

        let packed_buf = do_serialize(&RuneQueryParams::new(Some(&packed_val)), &cols);
        let value_buf = do_serialize(&RuneQueryParams::new(Some(&value_val)), &cols);
        assert_eq!(packed_buf, value_buf);
    }

    #[test]
    fn test_serialize_packed_bytes_wrong_length_errors() {
        let packed_val = rune_vec(vec![rune::to_value(
            rune::runtime::Bytes::from_slice([0u8; 8]).unwrap(),
        )
        .unwrap()]);
        let cols = [col_spec(
            "v",
            ColumnType::Vector {
                typ: Box::new(ColumnType::Native(NativeType::Float)),
                dimensions: 3,
            },
        )];
        let err = do_serialize_err(&RuneQueryParams::new(Some(&packed_val)), &cols);
        assert!(err.to_string().contains("12 bytes"), "got: {err}");
    }

    #[test]
    fn test_serialize_text_produces_same_bytes_as_native() {
        let rune_val = rune_tuple(vec![rune_string("hello world")]);
        let rune_params = RuneQueryParams::new(Some(&rune_val));

        let native_vals = ("hello world",);

        let cols = [col_spec("a", ColumnType::Native(NativeType::Text))];
        let ctx = RowSerializationContext::from_specs(&cols);

        let mut rune_buf = Vec::new();
        let mut rune_writer = RowWriter::new(&mut rune_buf);
        rune_params.serialize(&ctx, &mut rune_writer).unwrap();

        let mut native_buf = Vec::new();
        let mut native_writer = RowWriter::new(&mut native_buf);
        SerializeRow::serialize(&native_vals, &ctx, &mut native_writer).unwrap();

        assert_eq!(rune_buf, native_buf);
    }

    #[test]
    fn test_serialize_multiple_types_match_native() {
        let rune_val = rune_tuple(vec![
            rune_int(123),
            rune_float(9.99),
            rune_string("test"),
            rune_bool(false),
        ]);
        let rune_params = RuneQueryParams::new(Some(&rune_val));

        let native_vals = (123_i64, 9.99_f64, "test", false);

        let cols = [
            col_spec("a", ColumnType::Native(NativeType::BigInt)),
            col_spec("b", ColumnType::Native(NativeType::Double)),
            col_spec("c", ColumnType::Native(NativeType::Text)),
            col_spec("d", ColumnType::Native(NativeType::Boolean)),
        ];
        let ctx = RowSerializationContext::from_specs(&cols);

        let mut rune_buf = Vec::new();
        let mut rune_writer = RowWriter::new(&mut rune_buf);
        rune_params.serialize(&ctx, &mut rune_writer).unwrap();

        let mut native_buf = Vec::new();
        let mut native_writer = RowWriter::new(&mut native_buf);
        SerializeRow::serialize(&native_vals, &ctx, &mut native_writer).unwrap();

        assert_eq!(rune_buf, native_buf);
    }

    // ── duration tests ──────────────────────────────────────────────

    #[rstest]
    #[case("45ns", 0, 0, 45)]
    #[case("32us", 0, 0, 32 * 1_000)]
    #[case("22ms", 0, 0, 22 * 1_000_000)]
    #[case("15s", 0, 0, 15 * NS_MULT)]
    #[case("2m", 0, 0, 2 * 60 * NS_MULT)]
    #[case("4h", 0, 0, 4 * 3_600 * NS_MULT)]
    #[case("3d", 0, 3, 0)]
    #[case("1w", 0, 7, 0)]
    #[case("1mo", 1, 0, 0)]
    #[case("1y", 12, 0, 0)]
    #[case("45m1s", 0, 0, (45 * 60 + 1) * NS_MULT)]
    #[case("3d21h13m", 0, 3, (21 * 3_600 + 13 * 60) * NS_MULT)]
    #[case("1y3mo2w6d13h14m23s", 15, 20, (13 * 3_600 + 14 * 60 + 23) * NS_MULT)]
    fn test_to_scylla_value_duration_pos(
        #[case] input: String,
        #[case] mo: i32,
        #[case] d: i32,
        #[case] ns: i64,
    ) {
        let expected = format!("{mo:?}mo{d:?}d{ns:?}ns");
        let duration_rune_str = rune_string(input.as_str());
        let actual = to_scylla_value(
            &duration_rune_str,
            &ColumnType::Native(NativeType::Duration),
        );
        assert_eq!(actual.unwrap().unwrap().to_string(), expected);
    }

    #[rstest]
    #[case("")]
    #[case(" ")]
    #[case("\n")]
    #[case("1")]
    #[case("m1")]
    #[case("1mm")]
    #[case("1mom")]
    #[case("fake")]
    #[case("1d2h3m4h")]
    fn test_to_scylla_value_duration_neg(#[case] input: String) {
        let duration_rune_str = rune_string(input.as_str());
        let actual = to_scylla_value(
            &duration_rune_str,
            &ColumnType::Native(NativeType::Duration),
        );
        assert!(
            matches!(
                actual,
                Err(ref box_err) if matches!(**box_err, CassError(CassErrorKind::QueryParamConversion(_, _, _)))
            ),
            "{}",
            format!("Error was not raised for the {input:?} input. Result: {actual:?}")
        );
    }
}
