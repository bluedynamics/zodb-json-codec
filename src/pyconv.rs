//! Direct PickleValue ↔ Py<PyAny> conversion, bypassing serde_json::Value.
//!
//! This module provides the fast path for the Python dict/ZODB APIs
//! (`pickle_to_dict`, `dict_to_pickle`, `decode_zodb_record`, `encode_zodb_record`).
//! It handles all JSON markers, known type detection, BTree flattening, and
//! persistent ref compact/expand in a single tree walk.
//!
//! The JSON string API (`pickle_to_json`, `json_to_pickle`) still uses
//! json.rs + serde_json::Value.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use pyo3::prelude::*;
use pyo3::intern;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString};

use crate::json_writer::MAX_RETAINED_CAPACITY;
use crate::btrees;
use crate::encode::{encode_value_into, write_bytes_val, write_global, write_int, write_string};
use crate::error::CodecError;
use crate::known_types;
use crate::opcodes::*;
use crate::types::{InstanceData, PickleValue};

const MAX_DEPTH: usize = 1000;

thread_local! {
    /// Recursion depth of the Python-object encoders on this thread.
    static ENCODE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// RAII guard: one container level (dict or list) of encoder recursion. Fails
/// past MAX_DEPTH so a crafted deeply nested input raises ValueError instead of
/// overflowing the stack. Scalars are not counted: the two entry points take the
/// guard only in their dict and list branches, because a guard per value costs
/// two `__tls_get_addr` calls and measured about 9% of encode time.
/// (Held in a local named `_depth`; dropping it on any exit keeps the counter balanced.)
struct DepthGuard;

impl DepthGuard {
    #[inline]
    fn enter() -> PyResult<Self> {
        ENCODE_DEPTH.with(|d| {
            if d.get() >= MAX_DEPTH {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "maximum nesting depth exceeded",
                ));
            }
            d.set(d.get() + 1);
            Ok(DepthGuard)
        })
    }
}

impl Drop for DepthGuard {
    #[inline]
    fn drop(&mut self) {
        ENCODE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

// ---------------------------------------------------------------------------
// Forward direction: PickleValue → Py<PyAny>
// ---------------------------------------------------------------------------

/// Convert a PickleValue AST directly to a Python object with marker dicts.
///
/// When `compact_refs` is true, ZODB persistent references are compacted inline
/// (hex OID strings instead of nested tuple/bytes).
pub fn pickle_value_to_pyobject(
    py: Python<'_>,
    val: &PickleValue,
    compact_refs: bool,
) -> PyResult<Py<PyAny>> {
    pickle_value_to_pyobject_impl(py, val, compact_refs, false, 0)
}

/// Like `pickle_value_to_pyobject` but sanitizes strings containing null bytes
/// for PostgreSQL JSONB compatibility (replaces with `{"@ns": base64}` markers).
pub fn pickle_value_to_pyobject_pg(
    py: Python<'_>,
    val: &PickleValue,
    compact_refs: bool,
) -> PyResult<Py<PyAny>> {
    pickle_value_to_pyobject_impl(py, val, compact_refs, true, 0)
}

/// Collect all persistent reference OIDs from a PickleValue tree.
///
/// OIDs are returned as i64 (big-endian interpretation of the 8-byte ZODB OID).
/// Counts what `ZODB.serialize.referencesf` counts: `(oid, klass)` tuples and bare
/// oids. List forms ('w' weakref, 'm'/'n' multi-database) are not local references.
pub fn collect_refs_from_pickle_value(val: &PickleValue, refs: &mut Vec<i64>) {
    match val {
        PickleValue::PersistentRef(inner) => {
            // (oid, klass) tuples and bare oids (classes with __getnewargs__) are local
            // references; list forms ('w' weakref, 'm'/'n' multi-database) are not,
            // matching ZODB.serialize.referencesf. The 8-byte check only guards
            // against malformed input: ZODB oids are always 8 bytes.
            let oid = match inner.as_ref() {
                PickleValue::Tuple(items) => match items.first() {
                    Some(PickleValue::Bytes(oid)) => Some(oid),
                    _ => None,
                },
                PickleValue::Bytes(oid) => Some(oid),
                _ => None,
            };
            if let Some(oid) = oid {
                if let Ok(arr) = <[u8; 8]>::try_from(oid.as_slice()) {
                    refs.push(i64::from_be_bytes(arr));
                }
            }
        }
        PickleValue::List(items)
        | PickleValue::Tuple(items)
        | PickleValue::Set(items)
        | PickleValue::FrozenSet(items) => {
            for item in items {
                collect_refs_from_pickle_value(item, refs);
            }
        }
        PickleValue::Dict(pairs) => {
            for (k, v) in pairs {
                collect_refs_from_pickle_value(k, refs);
                collect_refs_from_pickle_value(v, refs);
            }
        }
        PickleValue::Instance(inst) => {
            collect_refs_from_pickle_value(&inst.state, refs);
            if let Some(pairs) = &inst.dict_items {
                for (k, v) in pairs.iter() {
                    collect_refs_from_pickle_value(k, refs);
                    collect_refs_from_pickle_value(v, refs);
                }
            }
            if let Some(items) = &inst.list_items {
                for item in items.iter() {
                    collect_refs_from_pickle_value(item, refs);
                }
            }
        }
        PickleValue::Reduce { args, dict_items, list_items, state, .. } => {
            collect_refs_from_pickle_value(args, refs);
            if let Some(state) = state {
                collect_refs_from_pickle_value(state, refs);
            }
            if let Some(pairs) = dict_items {
                for (k, v) in pairs.iter() {
                    collect_refs_from_pickle_value(k, refs);
                    collect_refs_from_pickle_value(v, refs);
                }
            }
            if let Some(items) = list_items {
                for item in items.iter() {
                    collect_refs_from_pickle_value(item, refs);
                }
            }
        }
        _ => {}
    }
}

/// Convert SETITEMS pairs to a Python list of [key, value] lists.
fn pairs_to_pylist(
    py: Python<'_>,
    pairs: &[(PickleValue, PickleValue)],
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    let mut out = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        let pk = pickle_value_to_pyobject_impl(py, k, compact_refs, sanitize_nulls, depth + 1)?;
        let pv = pickle_value_to_pyobject_impl(py, v, compact_refs, sanitize_nulls, depth + 1)?;
        out.push(PyList::new(py, [pk, pv])?.into_any().unbind());
    }
    Ok(PyList::new(py, out)?.into_any().unbind())
}

/// Convert APPENDS items to a Python list.
fn items_to_pylist(
    py: Python<'_>,
    items: &[PickleValue],
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    let py_items: PyResult<Vec<Py<PyAny>>> = items
        .iter()
        .map(|i| pickle_value_to_pyobject_impl(py, i, compact_refs, sanitize_nulls, depth + 1))
        .collect();
    Ok(PyList::new(py, py_items?)?.into_any().unbind())
}

/// Core implementation with optional null-byte sanitization for PG JSONB.
fn pickle_value_to_pyobject_impl(
    py: Python<'_>,
    val: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    if depth > MAX_DEPTH {
        return Err(pyo3::exceptions::PyValueError::new_err("maximum nesting depth exceeded"));
    }
    match val {
        PickleValue::None => Ok(py.None()),
        PickleValue::Bool(b) => Ok(b.into_pyobject(py)?.to_owned().into_any().unbind()),
        PickleValue::Int(i) => Ok(i.into_pyobject(py)?.into_any().unbind()),
        PickleValue::BigInt(bi) => {
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@bi"), bi.to_string())?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::Float(f) => Ok(f.into_pyobject(py)?.into_any().unbind()),
        PickleValue::String(s) => {
            if sanitize_nulls && s.contains('\0') {
                // PG JSONB cannot store \u0000 — base64-encode with @ns marker
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@ns"), BASE64.encode(s.as_bytes()))?;
                Ok(dict.into_any().unbind())
            } else {
                Ok(s.into_pyobject(py)?.into_any().unbind())
            }
        }
        PickleValue::Bytes(b) => {
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@b"), BASE64.encode(b))?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::List(items) => {
            let py_items: PyResult<Vec<Py<PyAny>>> = items
                .iter()
                .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                .collect();
            let list = PyList::new(py, py_items?)?;
            Ok(list.into_any().unbind())
        }
        PickleValue::Tuple(items) => {
            let py_items: PyResult<Vec<Py<PyAny>>> = items
                .iter()
                .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                .collect();
            let list = PyList::new(py, py_items?)?;
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@t"), list)?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::Dict(pairs) => {
            // Pre-scan: check if all keys are strings to avoid double processing
            let all_string_keys = pairs.iter().all(|(k, _)| matches!(k, PickleValue::String(_)));
            if all_string_keys {
                let dict = PyDict::new(py);
                for (k, v) in pairs {
                    if let PickleValue::String(key) = k {
                        let py_key = if crate::json::key_needs_ns_escape(key, sanitize_nulls) {
                            // Same form the JSON writer uses: "@ns:<base64>" as the key string
                            format!("@ns:{}", BASE64.encode(key.as_bytes()))
                                .into_pyobject(py)?
                                .into_any()
                                .unbind()
                        } else {
                            key.into_pyobject(py)?.into_any().unbind()
                        };
                        dict.set_item(py_key, pickle_value_to_pyobject_impl(py, v, compact_refs, sanitize_nulls, depth + 1)?)?;
                    }
                }
                Ok(dict.into_any().unbind())
            } else {
                // Non-string keys: use @d format
                let py_pairs: PyResult<Vec<Py<PyAny>>> = pairs
                    .iter()
                    .map(|(k, v)| {
                        let pk = pickle_value_to_pyobject_impl(py, k, compact_refs, sanitize_nulls, depth + 1)?;
                        let pv = pickle_value_to_pyobject_impl(py, v, compact_refs, sanitize_nulls, depth + 1)?;
                        let pair = PyList::new(py, [pk, pv])?;
                        Ok(pair.into_any().unbind())
                    })
                    .collect();
                let arr = PyList::new(py, py_pairs?)?;
                let d = PyDict::new(py);
                d.set_item(intern!(py, "@d"), arr)?;
                Ok(d.into_any().unbind())
            }
        }
        PickleValue::Set(items) => {
            let py_items: PyResult<Vec<Py<PyAny>>> = items
                .iter()
                .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                .collect();
            let list = PyList::new(py, py_items?)?;
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@set"), list)?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::FrozenSet(items) => {
            let py_items: PyResult<Vec<Py<PyAny>>> = items
                .iter()
                .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                .collect();
            let list = PyList::new(py, py_items?)?;
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@fset"), list)?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::Global { module, name } => {
            let cls_list = PyList::new(py, [module.as_str(), name.as_str()])?;
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@cls"), cls_list)?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::Instance(inst) => {
            let InstanceData { module, name, state, dict_items, list_items, newobj } = inst.as_ref();
            // Try known type handlers first (e.g., uuid.UUID)
            if let Some(obj) =
                try_instance_to_pyobject(py, module, name, state, compact_refs)?
            {
                return Ok(obj);
            }
            // Try BTree state flattening
            let state_obj = if let Some(info) = btrees::classify_btree(module, name) {
                btree_state_to_pyobject_impl(py, &info, state, compact_refs, sanitize_nulls, depth + 1)?
            } else {
                pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth + 1)?
            };
            if module.is_empty() && name.is_empty() {
                // Anonymous instance
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@inst"), state_obj)?;
                Ok(dict.into_any().unbind())
            } else {
                let cls_list = PyList::new(py, [module.as_str(), name.as_str()])?;
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@cls"), cls_list)?;
                dict.set_item(intern!(py, "@s"), state_obj)?;
                if !newobj {
                    dict.set_item(intern!(py, "@newobj"), false)?;
                }
                // SETITEMS/APPENDS data of dict/list subclasses (same keys as the JSON writer)
                if let Some(pairs) = dict_items {
                    dict.set_item(intern!(py, "@items"), pairs_to_pylist(py, pairs, compact_refs, sanitize_nulls, depth)?)?;
                }
                if let Some(items) = list_items {
                    dict.set_item(intern!(py, "@appends"), items_to_pylist(py, items, compact_refs, sanitize_nulls, depth)?)?;
                }
                Ok(dict.into_any().unbind())
            }
        }
        PickleValue::PersistentRef(inner) => {
            if compact_refs {
                compact_ref_to_pyobject_impl(py, inner, compact_refs, sanitize_nulls, depth + 1)
            } else {
                let inner_obj = pickle_value_to_pyobject_impl(py, inner, compact_refs, sanitize_nulls, depth + 1)?;
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@ref"), inner_obj)?;
                Ok(dict.into_any().unbind())
            }
        }
        PickleValue::Reduce { callable, args, dict_items, list_items, newobj, state } => {
            // Try known type handlers first (datetime, Decimal, set, etc.); a REDUCE
            // that carried BUILD state is never one of them.
            if state.is_none() {
                if let Some(obj) =
                    try_reduce_to_pyobject_impl(py, callable, args, compact_refs, sanitize_nulls, depth)?
                {
                    return Ok(obj);
                }
            }
            // Fall back to generic @reduce
            let callable_obj = pickle_value_to_pyobject_impl(py, callable, compact_refs, sanitize_nulls, depth + 1)?;
            let args_obj = pickle_value_to_pyobject_impl(py, args, compact_refs, sanitize_nulls, depth + 1)?;
            let inner_dict = PyDict::new(py);
            inner_dict.set_item(intern!(py, "callable"), callable_obj)?;
            inner_dict.set_item(intern!(py, "args"), args_obj)?;
            if let Some(pairs) = dict_items {
                inner_dict.set_item(intern!(py, "items"), pairs_to_pylist(py, pairs, compact_refs, sanitize_nulls, depth)?)?;
            }
            if let Some(items) = list_items {
                inner_dict.set_item(intern!(py, "appends"), items_to_pylist(py, items, compact_refs, sanitize_nulls, depth)?)?;
            }
            if *newobj {
                inner_dict.set_item(intern!(py, "newobj"), true)?;
            }
            if let Some(st) = state {
                inner_dict.set_item(
                    intern!(py, "state"),
                    pickle_value_to_pyobject_impl(py, st, compact_refs, sanitize_nulls, depth + 1)?,
                )?;
            }
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@reduce"), inner_dict)?;
            Ok(dict.into_any().unbind())
        }
        PickleValue::RawPickle(data) => {
            let dict = PyDict::new(py);
            dict.set_item(intern!(py, "@pkl"), BASE64.encode(data))?;
            Ok(dict.into_any().unbind())
        }
    }
}

// ---------------------------------------------------------------------------
// Forward: persistent ref compaction
// ---------------------------------------------------------------------------

/// Compact a ZODB persistent ref directly to Py<PyAny>.
/// inner is typically Tuple([Bytes(oid), None_or_Global])
fn compact_ref_to_pyobject_impl(
    py: Python<'_>,
    inner: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    if let PickleValue::Tuple(items) = inner {
        if items.len() == 2 {
            if let PickleValue::Bytes(oid) = &items[0] {
                let hex = hex::encode(oid);
                let dict = PyDict::new(py);
                match &items[1] {
                    PickleValue::None => {
                        dict.set_item(intern!(py, "@ref"), &hex)?;
                        return Ok(dict.into_any().unbind());
                    }
                    PickleValue::Global { module, name } => {
                        let class_path = if module.is_empty() {
                            name.clone()
                        } else {
                            format!("{module}.{name}")
                        };
                        let ref_list = PyList::new(py, [hex.as_str(), class_path.as_str()])?;
                        dict.set_item(intern!(py, "@ref"), ref_list)?;
                        return Ok(dict.into_any().unbind());
                    }
                    _ => {}
                }
            }
        }
    }
    // Fallback: generic ref
    let inner_obj = pickle_value_to_pyobject_impl(py, inner, compact_refs, sanitize_nulls, depth)?;
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@ref"), inner_obj)?;
    Ok(dict.into_any().unbind())
}

// ---------------------------------------------------------------------------
// Forward: known type handlers (PickleValue → Py<PyAny>)
// ---------------------------------------------------------------------------

/// Try to convert a known REDUCE to a compact typed Py<PyAny>.
fn try_reduce_to_pyobject_impl(
    py: Python<'_>,
    callable: &PickleValue,
    args: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Option<Py<PyAny>>> {
    let (module, name) = match callable {
        PickleValue::Global { module, name } => (module.as_str(), name.as_str()),
        _ => return Ok(None),
    };

    match (module, name) {
        ("datetime", "datetime") => encode_datetime_pyobject(py, args, compact_refs),
        ("datetime", "date") => encode_date_pyobject(py, args),
        ("datetime", "time") => encode_time_pyobject(py, args, compact_refs),
        ("datetime", "timedelta") => encode_timedelta_pyobject(py, args),
        ("decimal", "Decimal") => encode_decimal_pyobject(py, args),
        ("builtins", "set") => encode_set_pyobject_impl(py, args, compact_refs, sanitize_nulls, depth + 1),
        ("builtins", "frozenset") => encode_frozenset_pyobject_impl(py, args, compact_refs, sanitize_nulls, depth + 1),
        _ => Ok(None),
    }
}

fn encode_datetime_pyobject(
    py: Python<'_>,
    args: &PickleValue,
    _compact_refs: bool,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) => items,
        _ => return Ok(None),
    };
    let dt_bytes = match tuple_items.first() {
        Some(PickleValue::Bytes(b)) if b.len() == 10 => b,
        _ => return Ok(None),
    };
    let (year, month, day, hour, min, sec, us) = match known_types::decode_datetime_bytes(dt_bytes)
    {
        Some(v) => v,
        None => return Ok(None),
    };
    let iso = known_types::format_datetime_iso(year, month, day, hour, min, sec, us);

    let dict = PyDict::new(py);
    if tuple_items.len() == 1 {
        // Naive datetime
        dict.set_item(intern!(py, "@dt"), &iso)?;
        Ok(Some(dict.into_any().unbind()))
    } else if tuple_items.len() == 2 {
        // We need a to_json callback for extract_tz_info — use a dummy that
        // only handles the pytz args case (simple types: string, int).
        let to_json_dummy =
            |pv: &PickleValue| -> Result<serde_json::Value, CodecError> {
                match pv {
                    PickleValue::String(s) => Ok(serde_json::Value::String(s.clone())),
                    PickleValue::Int(i) => Ok(serde_json::json!(*i)),
                    PickleValue::Float(f) => Ok(serde_json::json!(*f)),
                    PickleValue::None => Ok(serde_json::Value::Null),
                    _ => Ok(serde_json::Value::Null),
                }
            };
        match known_types::extract_tz_info(&tuple_items[1], &to_json_dummy)? {
            Some(known_types::TzInfo::FixedOffset(secs)) => {
                let offset = known_types::format_offset(secs);
                dict.set_item(intern!(py, "@dt"), format!("{iso}{offset}"))?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::PytzUtc) => {
                dict.set_item(intern!(py, "@dt"), format!("{iso}+00:00"))?;
                dict.set_item(intern!(py, "@tz"), pytz_utc_tz_pydict(py)?)?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::Pytz { name, args: tz_args }) => {
                dict.set_item(intern!(py, "@dt"), &iso)?;
                let tz_dict = PyDict::new(py);
                let py_args: PyResult<Vec<Py<PyAny>>> = tz_args
                    .iter()
                    .map(|a| json_value_to_simple_pyobject(py, a))
                    .collect();
                let py_list = PyList::new(py, py_args?)?;
                tz_dict.set_item(intern!(py, "pytz"), py_list)?;
                tz_dict.set_item(intern!(py, "name"), &name)?;
                dict.set_item(intern!(py, "@tz"), tz_dict)?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::ZoneInfo(key)) => {
                dict.set_item(intern!(py, "@dt"), &iso)?;
                let tz_dict = PyDict::new(py);
                tz_dict.set_item(intern!(py, "zoneinfo"), &key)?;
                dict.set_item(intern!(py, "@tz"), tz_dict)?;
                Ok(Some(dict.into_any().unbind()))
            }
            None => {
                // Unknown tz — fall through to generic @reduce
                Ok(None)
            }
        }
    } else {
        Ok(None)
    }
}

/// `@tz` dict for `pytz.UTC`: `{"pytz": ["UTC"], "name": "UTC"}`.
fn pytz_utc_tz_pydict(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let tz_dict = PyDict::new(py);
    tz_dict.set_item(intern!(py, "pytz"), PyList::new(py, [known_types::PYTZ_UTC_ZONE])?)?;
    tz_dict.set_item(intern!(py, "name"), known_types::PYTZ_UTC_ZONE)?;
    Ok(tz_dict)
}

/// Convert a serde_json::Value (only simple types) to a Py<PyAny>.
/// Used for pytz timezone args which come back from extract_tz_info as serde_json::Value.
fn json_value_to_simple_pyobject(
    py: Python<'_>,
    val: &serde_json::Value,
) -> PyResult<Py<PyAny>> {
    match val {
        serde_json::Value::String(s) => Ok(s.into_pyobject(py)?.into_any().unbind()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(i.into_pyobject(py)?.into_any().unbind())
            } else if let Some(f) = n.as_f64() {
                Ok(f.into_pyobject(py)?.into_any().unbind())
            } else {
                Ok(py.None())
            }
        }
        serde_json::Value::Null => Ok(py.None()),
        _ => Ok(py.None()),
    }
}

fn encode_date_pyobject(
    py: Python<'_>,
    args: &PickleValue,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if items.len() == 1 => items,
        _ => return Ok(None),
    };
    let bytes = match &tuple_items[0] {
        PickleValue::Bytes(b) if b.len() == 4 => b,
        _ => return Ok(None),
    };
    let year = (bytes[0] as u16) * 256 + bytes[1] as u16;
    let month = bytes[2];
    let day = bytes[3];
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@date"), format!("{year:04}-{month:02}-{day:02}"))?;
    Ok(Some(dict.into_any().unbind()))
}

fn encode_time_pyobject(
    py: Python<'_>,
    args: &PickleValue,
    _compact_refs: bool,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if !items.is_empty() => items,
        _ => return Ok(None),
    };
    let bytes = match &tuple_items[0] {
        PickleValue::Bytes(b) if b.len() == 6 => b,
        _ => return Ok(None),
    };
    let (hour, min, sec, us) = match known_types::decode_time_bytes(bytes) {
        Some(v) => v,
        None => return Ok(None),
    };
    let time_str = if us > 0 {
        format!("{hour:02}:{min:02}:{sec:02}.{us:06}")
    } else {
        format!("{hour:02}:{min:02}:{sec:02}")
    };

    let dict = PyDict::new(py);
    if tuple_items.len() == 1 {
        dict.set_item(intern!(py, "@time"), &time_str)?;
        Ok(Some(dict.into_any().unbind()))
    } else if tuple_items.len() == 2 {
        let to_json_dummy =
            |pv: &PickleValue| -> Result<serde_json::Value, CodecError> {
                match pv {
                    PickleValue::String(s) => Ok(serde_json::Value::String(s.clone())),
                    PickleValue::Int(i) => Ok(serde_json::json!(*i)),
                    _ => Ok(serde_json::Value::Null),
                }
            };
        match known_types::extract_tz_info(&tuple_items[1], &to_json_dummy)? {
            Some(known_types::TzInfo::FixedOffset(secs)) => {
                let offset = known_types::format_offset(secs);
                dict.set_item(intern!(py, "@time"), format!("{time_str}{offset}"))?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::PytzUtc) => {
                dict.set_item(intern!(py, "@time"), format!("{time_str}+00:00"))?;
                dict.set_item(intern!(py, "@tz"), pytz_utc_tz_pydict(py)?)?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::Pytz { name, args: tz_args }) => {
                dict.set_item(intern!(py, "@time"), &time_str)?;
                let tz_dict = PyDict::new(py);
                let py_args: PyResult<Vec<Py<PyAny>>> = tz_args
                    .iter()
                    .map(|a| json_value_to_simple_pyobject(py, a))
                    .collect();
                let py_list = PyList::new(py, py_args?)?;
                tz_dict.set_item(intern!(py, "pytz"), py_list)?;
                tz_dict.set_item(intern!(py, "name"), &name)?;
                dict.set_item(intern!(py, "@tz"), tz_dict)?;
                Ok(Some(dict.into_any().unbind()))
            }
            Some(known_types::TzInfo::ZoneInfo(key)) => {
                dict.set_item(intern!(py, "@time"), &time_str)?;
                let tz_dict = PyDict::new(py);
                tz_dict.set_item(intern!(py, "zoneinfo"), &key)?;
                dict.set_item(intern!(py, "@tz"), tz_dict)?;
                Ok(Some(dict.into_any().unbind()))
            }
            None => {
                // Unknown tz — fall through to generic @reduce
                Ok(None)
            }
        }
    } else {
        Ok(None)
    }
}

fn encode_timedelta_pyobject(
    py: Python<'_>,
    args: &PickleValue,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if items.len() == 3 => items,
        _ => return Ok(None),
    };
    let days = match &tuple_items[0] {
        PickleValue::Int(i) => *i,
        _ => return Ok(None),
    };
    let secs = match &tuple_items[1] {
        PickleValue::Int(i) => *i,
        _ => return Ok(None),
    };
    let us = match &tuple_items[2] {
        PickleValue::Int(i) => *i,
        _ => return Ok(None),
    };
    let list = PyList::new(py, [days, secs, us])?;
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@td"), list)?;
    Ok(Some(dict.into_any().unbind()))
}

fn encode_decimal_pyobject(
    py: Python<'_>,
    args: &PickleValue,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if items.len() == 1 => items,
        _ => return Ok(None),
    };
    let s = match &tuple_items[0] {
        PickleValue::String(s) => s,
        _ => return Ok(None),
    };
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@dec"), s.as_str())?;
    Ok(Some(dict.into_any().unbind()))
}

fn encode_set_pyobject_impl(
    py: Python<'_>,
    args: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if items.len() == 1 => items,
        _ => return Ok(None),
    };
    let list_items = match &tuple_items[0] {
        PickleValue::List(items) => items,
        _ => return Ok(None),
    };
    let py_items: PyResult<Vec<Py<PyAny>>> = list_items
        .iter()
        .map(|i| pickle_value_to_pyobject_impl(py, i, compact_refs, sanitize_nulls, depth))
        .collect();
    let list = PyList::new(py, py_items?)?;
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@set"), list)?;
    Ok(Some(dict.into_any().unbind()))
}

fn encode_frozenset_pyobject_impl(
    py: Python<'_>,
    args: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Option<Py<PyAny>>> {
    let tuple_items = match args {
        PickleValue::Tuple(items) if items.len() == 1 => items,
        _ => return Ok(None),
    };
    let list_items = match &tuple_items[0] {
        PickleValue::List(items) => items,
        _ => return Ok(None),
    };
    let py_items: PyResult<Vec<Py<PyAny>>> = list_items
        .iter()
        .map(|i| pickle_value_to_pyobject_impl(py, i, compact_refs, sanitize_nulls, depth))
        .collect();
    let list = PyList::new(py, py_items?)?;
    let dict = PyDict::new(py);
    dict.set_item(intern!(py, "@fset"), list)?;
    Ok(Some(dict.into_any().unbind()))
}

/// Try to convert a known Instance to a compact typed Py<PyAny>.
fn try_instance_to_pyobject(
    py: Python<'_>,
    module: &str,
    name: &str,
    state: &PickleValue,
    _compact_refs: bool,
) -> PyResult<Option<Py<PyAny>>> {
    match (module, name) {
        ("uuid", "UUID") => encode_uuid_pyobject(py, state),
        _ => Ok(None),
    }
}

fn encode_uuid_pyobject(
    py: Python<'_>,
    state: &PickleValue,
) -> PyResult<Option<Py<PyAny>>> {
    let pairs = match state {
        PickleValue::Dict(pairs) => pairs,
        _ => return Ok(None),
    };
    for (k, v) in pairs {
        if let PickleValue::String(key) = k {
            if key == "int" {
                let int_val = match v {
                    PickleValue::Int(i) => *i as u128,
                    PickleValue::BigInt(bi) => {
                        let (_, bytes) = bi.to_bytes_be();
                        let mut val: u128 = 0;
                        for b in bytes {
                            val = (val << 8) | b as u128;
                        }
                        val
                    }
                    _ => return Ok(None),
                };
                let hex = format!("{int_val:032x}");
                let uuid_str = format!(
                    "{}-{}-{}-{}-{}",
                    &hex[0..8],
                    &hex[8..12],
                    &hex[12..16],
                    &hex[16..20],
                    &hex[20..32]
                );
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@uuid"), &uuid_str)?;
                return Ok(Some(dict.into_any().unbind()));
            }
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Forward: BTree state → Py<PyAny>
// ---------------------------------------------------------------------------

/// Convert a BTree state PickleValue to flattened Py<PyAny>.
pub fn btree_state_to_pyobject(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    state: &PickleValue,
    compact_refs: bool,
) -> PyResult<Py<PyAny>> {
    btree_state_to_pyobject_impl(py, info, state, compact_refs, false, 0)
}

/// Like `btree_state_to_pyobject` but with null-byte sanitization for PG JSONB.
pub fn btree_state_to_pyobject_pg(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    state: &PickleValue,
    compact_refs: bool,
) -> PyResult<Py<PyAny>> {
    btree_state_to_pyobject_impl(py, info, state, compact_refs, true, 0)
}

/// Core BTree state conversion with optional null-byte sanitization.
fn btree_state_to_pyobject_impl(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    state: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    // Empty BTree: state is None
    if *state == PickleValue::None {
        return Ok(py.None());
    }

    match info.kind {
        btrees::BTreeNodeKind::BTree | btrees::BTreeNodeKind::TreeSet => {
            btree_node_to_pyobject_impl(py, info, state, compact_refs, sanitize_nulls, depth)
        }
        btrees::BTreeNodeKind::Bucket | btrees::BTreeNodeKind::Set => {
            bucket_to_pyobject_impl(py, info, state, compact_refs, sanitize_nulls, depth)
        }
    }
}

fn btree_node_to_pyobject_impl(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    state: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    let outer = match state {
        PickleValue::Tuple(items) => items,
        _ => return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth),
    };

    // Small inline BTree — 1-tuple
    if outer.len() == 1 {
        if let Some(flat_data) = btrees::unwrap_inline_btree(&outer[0]) {
            return format_flat_data_pyobject_impl(py, info, flat_data, compact_refs, sanitize_nulls, depth);
        }
        return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth);
    }

    // Large BTree with persistent refs — 2-tuple
    if outer.len() == 2 {
        if let PickleValue::Tuple(children) = &outer[0] {
            if btrees::children_has_refs(children) {
                let py_children: PyResult<Vec<Py<PyAny>>> = children
                    .iter()
                    .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                    .collect();
                let children_list = PyList::new(py, py_children?)?;
                let first_obj = pickle_value_to_pyobject_impl(py, &outer[1], compact_refs, sanitize_nulls, depth + 1)?;
                let dict = PyDict::new(py);
                dict.set_item(intern!(py, "@children"), children_list)?;
                dict.set_item(intern!(py, "@first"), first_obj)?;
                return Ok(dict.into_any().unbind());
            }
        }
        return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth);
    }

    pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth)
}

fn bucket_to_pyobject_impl(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    state: &PickleValue,
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    let outer = match state {
        PickleValue::Tuple(items) => items,
        _ => return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth),
    };

    // Standalone bucket — 1-tuple
    if outer.len() == 1 {
        if let PickleValue::Tuple(flat_data) = &outer[0] {
            return format_flat_data_pyobject_impl(py, info, flat_data, compact_refs, sanitize_nulls, depth);
        }
        return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth);
    }

    // Linked bucket — 2-tuple: (flat_data, next_ref)
    if outer.len() == 2 {
        if let PickleValue::Tuple(flat_data) = &outer[0] {
            let dict = PyDict::new(py);
            if info.is_map {
                let mut pairs = Vec::new();
                let mut i = 0;
                while i + 1 < flat_data.len() {
                    let k = pickle_value_to_pyobject_impl(py, &flat_data[i], compact_refs, sanitize_nulls, depth + 1)?;
                    let v = pickle_value_to_pyobject_impl(py, &flat_data[i + 1], compact_refs, sanitize_nulls, depth + 1)?;
                    let pair = PyList::new(py, [k, v])?;
                    pairs.push(pair.into_any().unbind());
                    i += 2;
                }
                let kv_list = PyList::new(py, pairs)?;
                dict.set_item(intern!(py, "@kv"), kv_list)?;
            } else {
                let py_keys: PyResult<Vec<Py<PyAny>>> = flat_data
                    .iter()
                    .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
                    .collect();
                let ks_list = PyList::new(py, py_keys?)?;
                dict.set_item(intern!(py, "@ks"), ks_list)?;
            }
            let next_obj = pickle_value_to_pyobject_impl(py, &outer[1], compact_refs, sanitize_nulls, depth + 1)?;
            dict.set_item(intern!(py, "@next"), next_obj)?;
            return Ok(dict.into_any().unbind());
        }
        return pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth);
    }

    pickle_value_to_pyobject_impl(py, state, compact_refs, sanitize_nulls, depth)
}

fn format_flat_data_pyobject_impl(
    py: Python<'_>,
    info: &btrees::BTreeClassInfo,
    items: &[PickleValue],
    compact_refs: bool,
    sanitize_nulls: bool,
    depth: usize,
) -> PyResult<Py<PyAny>> {
    let dict = PyDict::new(py);
    if info.is_map {
        let mut pairs = Vec::with_capacity(items.len() / 2);
        let mut i = 0;
        while i + 1 < items.len() {
            let k = pickle_value_to_pyobject_impl(py, &items[i], compact_refs, sanitize_nulls, depth + 1)?;
            let v = pickle_value_to_pyobject_impl(py, &items[i + 1], compact_refs, sanitize_nulls, depth + 1)?;
            let pair = PyList::new(py, [k, v])?;
            pairs.push(pair.into_any().unbind());
            i += 2;
        }
        let kv_list = PyList::new(py, pairs)?;
        dict.set_item(intern!(py, "@kv"), kv_list)?;
    } else {
        let py_keys: PyResult<Vec<Py<PyAny>>> = items
            .iter()
            .map(|item| pickle_value_to_pyobject_impl(py, item, compact_refs, sanitize_nulls, depth + 1))
            .collect();
        let ks_list = PyList::new(py, py_keys?)?;
        dict.set_item(intern!(py, "@ks"), ks_list)?;
    }
    Ok(dict.into_any().unbind())
}

// ---------------------------------------------------------------------------
// Reverse direction: Py<PyAny> → PickleValue
// ---------------------------------------------------------------------------

/// Python int to PickleValue: i64 when it fits, BigInt otherwise. The BigInt
/// extraction runs only after an OverflowError, so the hot path stays a single
/// extraction; any other error propagates unchanged.
fn int_to_pickle_value(obj: &Bound<'_, pyo3::PyAny>) -> PyResult<PickleValue> {
    match obj.extract::<i64>() {
        Ok(i) => Ok(PickleValue::Int(i)),
        Err(e) if e.is_instance_of::<pyo3::exceptions::PyOverflowError>(obj.py()) => {
            Ok(PickleValue::BigInt(obj.extract::<num_bigint::BigInt>()?))
        }
        Err(e) => Err(e),
    }
}

/// Convert a Python object to a PickleValue AST with marker detection.
///
/// When `expand_refs` is true, compact ZODB persistent refs are expanded inline.
pub fn pyobject_to_pickle_value(
    obj: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<PickleValue> {
    // Ordered by frequency in ZODB data: string > dict > int > none > float > list > bool
    if obj.is_instance_of::<PyString>() {
        let s: String = obj.extract()?;
        return Ok(PickleValue::String(s));
    }
    if obj.is_instance_of::<PyDict>() {
        let dict = obj.cast::<PyDict>()?;
        let _depth = DepthGuard::enter()?;
        return pydict_to_pickle_value(dict, expand_refs);
    }
    if obj.is_none() {
        return Ok(PickleValue::None);
    }
    // Check bool BEFORE int (bool is a subclass of int in Python)
    if obj.is_instance_of::<PyBool>() {
        let b: bool = obj.extract()?;
        return Ok(PickleValue::Bool(b));
    }
    if obj.is_instance_of::<PyInt>() {
        return int_to_pickle_value(obj);
    }
    if obj.is_instance_of::<PyFloat>() {
        let f: f64 = obj.extract()?;
        return Ok(PickleValue::Float(f));
    }
    if obj.is_instance_of::<PyList>() {
        let list = obj.cast::<PyList>()?;
        let _depth = DepthGuard::enter()?;
        let items: PyResult<Vec<PickleValue>> = list
            .iter()
            .map(|item| pyobject_to_pickle_value(&item, expand_refs))
            .collect();
        return Ok(PickleValue::List(items?));
    }
    // Anything else is a caller bug: refuse instead of pickling str(obj).
    Err(pyo3::exceptions::PyTypeError::new_err(format!(
        "cannot encode object of type {}; expected str, dict, list, int, float, bool, None \
         or a marker dict",
        obj.get_type().name()?
    )))
}

/// Convert a PyDict to PickleValue, checking for marker keys.
///
/// Optimized dispatch:
/// - len > 5: skip marker checks (no marker dict has more than 5 keys:
///   `@cls`, `@s`, `@newobj`, `@items`, `@appends`)
/// - len == 1: direct key match (avoids all hash-based get_item lookups)
/// - len 2-5: single-pass '@' scan, then targeted marker checks
fn pydict_to_pickle_value(
    dict: &Bound<'_, PyDict>,
    expand_refs: bool,
) -> PyResult<PickleValue> {
    let py = dict.py();
    let len = dict.len();

    // Fast path: no JSON marker dict has more than 5 keys (#32).
    if len > 5 {
        return plain_dict_to_pickle_value(dict, expand_refs);
    }

    if len == 0 {
        return Ok(PickleValue::Dict(vec![]));
    }

    // Fast path for single-key dicts: extract the key and match directly.
    // Avoids up to 15 hash-based get_item lookups for marker detection.
    // Common markers like @ref, @dt, @b are all single-key dicts.
    if len == 1 {
        let (k, v) = dict.iter().next().unwrap();
        if let Ok(s) = k.cast::<PyString>() {
            if let Ok(key) = s.to_str() {
                if key.starts_with('@') {
                    if let Some(pv) = try_decode_single_key_marker(py, key, &v, expand_refs)? {
                        return Ok(pv);
                    }
                }
                // Non-marker key, or marker with unrecognized value type
                return Ok(PickleValue::Dict(vec![(
                    PickleValue::String(dict_key(key)?.into_owned()),
                    pyobject_to_pickle_value(&v, expand_refs)?,
                )]));
            }
        }
        // Non-string key (int, tuple, None, ...): keep it as a pickle value
        return Ok(PickleValue::Dict(vec![(
            pyobject_to_pickle_value(&k, expand_refs)?,
            pyobject_to_pickle_value(&v, expand_refs)?,
        )]));
    }

    // For 2-4 key dicts: single-pass scan for '@' prefix.
    // Builds pairs inline — if no '@' found, the dict is already constructed.
    // If '@' found, breaks early and falls through to targeted marker checks.
    let mut pairs = Vec::with_capacity(len);
    let mut found_marker = false;
    for (k, v) in dict {
        if let Ok(s) = k.cast::<PyString>() {
            if let Ok(key_str) = s.to_str() {
                if key_str.starts_with('@') {
                    found_marker = true;
                    break;
                }
                pairs.push((
                    PickleValue::String(dict_key(key_str)?.into_owned()),
                    pyobject_to_pickle_value(&v, expand_refs)?,
                ));
                continue;
            }
        }
        // Non-string key (int, tuple, None, ...): keep it as a pickle value
        pairs.push((
            pyobject_to_pickle_value(&k, expand_refs)?,
            pyobject_to_pickle_value(&v, expand_refs)?,
        ));
    }
    if !found_marker {
        return Ok(PickleValue::Dict(pairs));
    }
    drop(pairs);

    // Multi-key marker dict — targeted checks, ordered by frequency.

    // @cls (+@s) is the most common multi-key marker pattern
    if let Some(cls_val) = dict.get_item(intern!(py, "@cls"))? {
        if let Ok(cls_list) = cls_val.cast::<PyList>() {
            if cls_list.len() == 2 {
                let module: String = cls_list.get_item(0)?.extract()?;
                let name: String = cls_list.get_item(1)?.extract()?;
                if let Some(state_val) = dict.get_item(intern!(py, "@s"))? {
                    let state = if let Some(info) = btrees::classify_btree(&module, &name) {
                        btree_state_from_pyobject(&info, &state_val, expand_refs)?
                    } else {
                        pyobject_to_pickle_value(&state_val, expand_refs)?
                    };
                    return Ok(PickleValue::Instance(Box::new(InstanceData {
                        module,
                        name,
                        state: Box::new(state),
                        dict_items: dict_items_from_pyobject(dict.get_item(intern!(py, "@items"))?, expand_refs, "@items")?,
                        list_items: list_items_from_pyobject(dict.get_item(intern!(py, "@appends"))?, expand_refs, "@appends")?,
                        newobj: !matches!(
                            dict.get_item(intern!(py, "@newobj"))?.map(|v| v.extract::<bool>()),
                            Some(Ok(false))
                        ),
                    })));
                }
                if dict.get_item(intern!(py, "@items"))?.is_some()
                    || dict.get_item(intern!(py, "@appends"))?.is_some()
                    || dict.get_item(intern!(py, "@newobj"))?.is_some()
                {
                    return Err(CodecError::InvalidData(
                        "@items/@appends/@newobj require an instance state (@s)".into(),
                    )
                    .into());
                }
                return Ok(PickleValue::Global { module, name });
            }
        }
    }

    // Known type markers: @dt (+@tz), @date, @time (+@tz), @td, @dec, @uuid
    if let Some(pv) = try_typed_pydict_to_pickle_value(dict, expand_refs)? {
        return Ok(pv);
    }

    // Remaining markers (rare in multi-key context)

    // @t — Tuple
    if let Some(v) = dict.get_item(intern!(py, "@t"))? {
        if let Ok(list) = v.cast::<PyList>() {
            let items: PyResult<Vec<PickleValue>> = list
                .iter()
                .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                .collect();
            return Ok(PickleValue::Tuple(items?));
        }
    }

    // @b — Bytes
    if let Some(v) = dict.get_item(intern!(py, "@b"))? {
        if let Ok(s) = v.extract::<String>() {
            let bytes = BASE64
                .decode(&s)
                .map_err(|e| CodecError::Json(format!("base64 decode: {e}")))?;
            return Ok(PickleValue::Bytes(bytes));
        }
    }

    // @bi — BigInt
    if let Some(v) = dict.get_item(intern!(py, "@bi"))? {
        if let Ok(s) = v.extract::<String>() {
            let bi: num_bigint::BigInt = s
                .parse()
                .map_err(|e| CodecError::Json(format!("bigint parse: {e}")))?;
            return Ok(PickleValue::BigInt(bi));
        }
    }

    // @d — Dict with non-string keys
    if let Some(v) = dict.get_item(intern!(py, "@d"))? {
        if let Ok(list) = v.cast::<PyList>() {
            let mut pairs = Vec::with_capacity(list.len());
            for pair_obj in list.iter() {
                if let Ok(pair_list) = pair_obj.cast::<PyList>() {
                    if pair_list.len() == 2 {
                        let k = pyobject_to_pickle_value(&pair_list.get_item(0)?, expand_refs)?;
                        let v = pyobject_to_pickle_value(&pair_list.get_item(1)?, expand_refs)?;
                        pairs.push((k, v));
                    }
                }
            }
            return Ok(PickleValue::Dict(pairs));
        }
    }

    // @set — Set
    if let Some(v) = dict.get_item(intern!(py, "@set"))? {
        if let Ok(list) = v.cast::<PyList>() {
            let items: PyResult<Vec<PickleValue>> = list
                .iter()
                .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                .collect();
            return Ok(PickleValue::Set(items?));
        }
    }

    // @fset — FrozenSet
    if let Some(v) = dict.get_item(intern!(py, "@fset"))? {
        if let Ok(list) = v.cast::<PyList>() {
            let items: PyResult<Vec<PickleValue>> = list
                .iter()
                .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                .collect();
            return Ok(PickleValue::FrozenSet(items?));
        }
    }

    // @ref — Persistent reference
    if let Some(v) = dict.get_item(intern!(py, "@ref"))? {
        if expand_refs {
            return expand_compact_ref(&v);
        } else {
            let inner = pyobject_to_pickle_value(&v, expand_refs)?;
            return Ok(PickleValue::PersistentRef(Box::new(inner)));
        }
    }

    // @pkl — Raw pickle
    if let Some(v) = dict.get_item(intern!(py, "@pkl"))? {
        if let Ok(s) = v.extract::<String>() {
            let bytes = BASE64
                .decode(&s)
                .map_err(|e| CodecError::Json(format!("base64 decode: {e}")))?;
            return Ok(PickleValue::RawPickle(bytes));
        }
    }

    // @reduce — Generic reduce
    if let Some(v) = dict.get_item(intern!(py, "@reduce"))? {
        if let Ok(reduce_dict) = v.cast::<PyDict>() {
            return reduce_dict_to_pickle_value(py, reduce_dict, expand_refs);
        }
    }

    // Fallback: regular dict with string keys
    plain_dict_to_pickle_value(dict, expand_refs)
}

/// Build a plain dict PickleValue from a PyDict (no marker checking; keys may be
/// any picklable value, string keys are the common case).
#[inline]
fn plain_dict_to_pickle_value(
    dict: &Bound<'_, PyDict>,
    expand_refs: bool,
) -> PyResult<PickleValue> {
    let mut pairs = Vec::with_capacity(dict.len());
    for (k, v) in dict {
        let key = match k.cast::<PyString>() {
            // `@ns:` keys written by the PG decoders decode back (#18)
            Ok(s) => PickleValue::String(dict_key(s.to_str()?)?.into_owned()),
            // Non-string key (int, tuple, None, ...): keep it as a pickle value
            Err(_) => pyobject_to_pickle_value(&k, expand_refs)?,
        };
        pairs.push((key, pyobject_to_pickle_value(&v, expand_refs)?));
    }
    Ok(PickleValue::Dict(pairs))
}

/// Fast path for single-key marker dicts.
/// Returns Some(PickleValue) if the marker was recognized and value type matched.
fn try_decode_single_key_marker(
    py: Python<'_>,
    key: &str,
    v: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<Option<PickleValue>> {
    match key {
        "@t" => {
            if let Ok(list) = v.cast::<PyList>() {
                let items: PyResult<Vec<PickleValue>> = list
                    .iter()
                    .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                    .collect();
                return Ok(Some(PickleValue::Tuple(items?)));
            }
        }
        "@b" => {
            if let Ok(s) = v.extract::<String>() {
                let bytes = BASE64
                    .decode(&s)
                    .map_err(|e| CodecError::Json(format!("base64 decode: {e}")))?;
                return Ok(Some(PickleValue::Bytes(bytes)));
            }
        }
        "@bi" => {
            if let Ok(s) = v.extract::<String>() {
                let bi: num_bigint::BigInt = s
                    .parse()
                    .map_err(|e| CodecError::Json(format!("bigint parse: {e}")))?;
                return Ok(Some(PickleValue::BigInt(bi)));
            }
        }
        "@d" => {
            if let Ok(list) = v.cast::<PyList>() {
                let mut pairs = Vec::with_capacity(list.len());
                for pair_obj in list.iter() {
                    if let Ok(pair_list) = pair_obj.cast::<PyList>() {
                        if pair_list.len() == 2 {
                            let k =
                                pyobject_to_pickle_value(&pair_list.get_item(0)?, expand_refs)?;
                            let v =
                                pyobject_to_pickle_value(&pair_list.get_item(1)?, expand_refs)?;
                            pairs.push((k, v));
                        }
                    }
                }
                return Ok(Some(PickleValue::Dict(pairs)));
            }
        }
        "@inst" => {
            return Ok(Some(PickleValue::Instance(Box::new(InstanceData {
                module: String::new(),
                name: String::new(),
                state: Box::new(pyobject_to_pickle_value(v, expand_refs)?),
                dict_items: None,
                list_items: None,
                newobj: true,
            }))));
        }
        "@set" => {
            if let Ok(list) = v.cast::<PyList>() {
                let items: PyResult<Vec<PickleValue>> = list
                    .iter()
                    .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                    .collect();
                return Ok(Some(PickleValue::Set(items?)));
            }
        }
        "@fset" => {
            if let Ok(list) = v.cast::<PyList>() {
                let items: PyResult<Vec<PickleValue>> = list
                    .iter()
                    .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                    .collect();
                return Ok(Some(PickleValue::FrozenSet(items?)));
            }
        }
        "@ref" => {
            if expand_refs {
                return Ok(Some(expand_compact_ref(v)?));
            } else {
                let inner = pyobject_to_pickle_value(v, expand_refs)?;
                return Ok(Some(PickleValue::PersistentRef(Box::new(inner))));
            }
        }
        "@pkl" => {
            if let Ok(s) = v.extract::<String>() {
                let bytes = BASE64
                    .decode(&s)
                    .map_err(|e| CodecError::Json(format!("base64 decode: {e}")))?;
                return Ok(Some(PickleValue::RawPickle(bytes)));
            }
        }
        "@dt" => {
            if let Ok(iso) = v.extract::<String>() {
                return Ok(Some(decode_datetime_from_pyobject(&iso, None, expand_refs)?));
            }
        }
        "@date" => {
            if let Ok(s) = v.extract::<String>() {
                return Ok(Some(decode_date_from_str(&s)?));
            }
        }
        "@time" => {
            if let Ok(s) = v.extract::<String>() {
                return Ok(Some(decode_time_from_pyobject(&s, None, expand_refs)?));
            }
        }
        "@td" => {
            if let Ok(list) = v.cast::<PyList>() {
                if list.len() == 3 {
                    let days: i64 = list.get_item(0)?.extract()?;
                    let secs: i64 = list.get_item(1)?.extract()?;
                    let us: i64 = list.get_item(2)?.extract()?;
                    return Ok(Some(PickleValue::Reduce {
                        callable: Box::new(PickleValue::Global {
                            module: "datetime".into(),
                            name: "timedelta".into(),
                        }),
                        args: Box::new(PickleValue::Tuple(vec![
                            PickleValue::Int(days),
                            PickleValue::Int(secs),
                            PickleValue::Int(us),
                        ])),
                        dict_items: None,
                        list_items: None,
                        newobj: false,
                        state: None,
                    }));
                }
            }
        }
        "@dec" => {
            if let Ok(s) = v.extract::<String>() {
                return Ok(Some(PickleValue::Reduce {
                    callable: Box::new(PickleValue::Global {
                        module: "decimal".into(),
                        name: "Decimal".into(),
                    }),
                    args: Box::new(PickleValue::Tuple(vec![PickleValue::String(s)])),
                    dict_items: None,
                    list_items: None,
                    newobj: false,
                    state: None,
                }));
            }
        }
        "@uuid" => {
            if let Ok(s) = v.extract::<String>() {
                return Ok(Some(decode_uuid_from_str(&s)?));
            }
        }
        "@cls" => {
            if let Ok(cls_list) = v.cast::<PyList>() {
                if cls_list.len() == 2 {
                    let module: String = cls_list.get_item(0)?.extract()?;
                    let name: String = cls_list.get_item(1)?.extract()?;
                    return Ok(Some(PickleValue::Global { module, name }));
                }
            }
        }
        "@ns" => {
            // String with NUL bytes, base64-encoded by the PG decode paths
            if let Ok(s) = v.cast::<PyString>() {
                return Ok(Some(PickleValue::String(decode_ns_marker(s.to_str()?)?)));
            }
        }
        "@reduce" => {
            if let Ok(reduce_dict) = v.cast::<PyDict>() {
                return Ok(Some(reduce_dict_to_pickle_value(py, reduce_dict, expand_refs)?));
            }
        }
        _ => {}
    }
    Ok(None)
}

// ---------------------------------------------------------------------------
// Reverse: persistent ref expansion
// ---------------------------------------------------------------------------

/// `[[k, v], ...]` (JSON `items` / `@items`) to SETITEMS pairs.
fn dict_items_from_pyobject(
    v: Option<Bound<'_, pyo3::PyAny>>,
    expand_refs: bool,
    key: &str,
) -> PyResult<Option<Box<Vec<(PickleValue, PickleValue)>>>> {
    let Some(v) = v else { return Ok(None) };
    let bad = || CodecError::InvalidData(format!("{key} must be a list of [key, value] pairs"));
    let list = v.cast::<PyList>().map_err(|_| bad())?;
    let mut pairs = Vec::with_capacity(list.len());
    for pair_obj in list.iter() {
        let pair = pair_obj.cast::<PyList>().map_err(|_| bad())?;
        if pair.len() != 2 {
            return Err(bad().into());
        }
        pairs.push((
            pyobject_to_pickle_value(&pair.get_item(0)?, expand_refs)?,
            pyobject_to_pickle_value(&pair.get_item(1)?, expand_refs)?,
        ));
    }
    Ok(Some(Box::new(pairs)))
}

/// `[v, ...]` (JSON `appends` / `@appends`) to APPENDS items.
fn list_items_from_pyobject(
    v: Option<Bound<'_, pyo3::PyAny>>,
    expand_refs: bool,
    key: &str,
) -> PyResult<Option<Box<Vec<PickleValue>>>> {
    let Some(v) = v else { return Ok(None) };
    let list = v
        .cast::<PyList>()
        .map_err(|_| CodecError::InvalidData(format!("{key} must be a list")))?;
    let items: PyResult<Vec<PickleValue>> =
        list.iter().map(|i| pyobject_to_pickle_value(&i, expand_refs)).collect();
    Ok(Some(Box::new(items?)))
}

/// `{"callable": ..., "args": ..., "items": ..., "appends": ...}` to a Reduce.
fn reduce_dict_to_pickle_value(
    py: Python<'_>,
    reduce_dict: &Bound<'_, PyDict>,
    expand_refs: bool,
) -> PyResult<PickleValue> {
    let callable_obj = reduce_dict
        .get_item(intern!(py, "callable"))?
        .unwrap_or_else(|| py.None().into_bound(py));
    let args_obj = reduce_dict
        .get_item(intern!(py, "args"))?
        .unwrap_or_else(|| py.None().into_bound(py));
    Ok(PickleValue::Reduce {
        callable: Box::new(pyobject_to_pickle_value(&callable_obj, expand_refs)?),
        args: Box::new(pyobject_to_pickle_value(&args_obj, expand_refs)?),
        dict_items: dict_items_from_pyobject(reduce_dict.get_item(intern!(py, "items"))?, expand_refs, "items")?,
        list_items: list_items_from_pyobject(reduce_dict.get_item(intern!(py, "appends"))?, expand_refs, "appends")?,
        // Strict `true`, like the serde reader: writers only ever emit a JSON true.
        newobj: reduce_dict
            .get_item(intern!(py, "newobj"))?
            .and_then(|v| v.cast::<PyBool>().ok().map(|b| b.is_true()))
            .unwrap_or(false),
        state: match reduce_dict.get_item(intern!(py, "state"))? {
            Some(v) => Some(Box::new(pyobject_to_pickle_value(&v, expand_refs)?)),
            None => None,
        },
    })
}

/// Decode a 16-char hex oid; ZODB oids are always 8 bytes.
fn decode_oid_hex(hex_str: &str) -> PyResult<Vec<u8>> {
    let oid = hex::decode(hex_str).map_err(|e| CodecError::Json(format!("hex decode: {e}")))?;
    if oid.len() != 8 {
        return Err(CodecError::InvalidData(format!(
            "@ref oid must be 8 bytes (16 hex chars), got {} bytes",
            oid.len()
        ))
        .into());
    }
    Ok(oid)
}

/// Parse the compact reference form `["oid_hex", "module.Class"]`.
///
/// ZODB's list-shaped ids ('w' weakref, 'm'/'n' multi-database) always carry a
/// tuple as second element, so two strings is unambiguous: those and anything else
/// return `None` and are encoded generically. A list that starts with a 16-char hex
/// string but has no class path string is malformed and an error.
fn parse_compact_ref(list: &Bound<'_, PyList>) -> PyResult<Option<(Vec<u8>, String, String)>> {
    if list.len() != 2 {
        return Ok(None);
    }
    let item0 = list.get_item(0)?;
    let item1 = list.get_item(1)?;
    let Ok(oid_py) = item0.cast::<PyString>() else {
        return Ok(None);
    };
    let oid_hex = oid_py.to_str()?;
    let Ok(cls_py) = item1.cast::<PyString>() else {
        if oid_hex.len() == 16 && oid_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CodecError::InvalidData(
                "malformed compact @ref: [oid, class] needs a class path string".into(),
            )
            .into());
        }
        return Ok(None);
    };
    let oid = decode_oid_hex(oid_hex)?;
    let class_path = cls_py.to_str()?;
    let (module, name) = match class_path.rfind('.') {
        Some(dot) => (class_path[..dot].to_string(), class_path[dot + 1..].to_string()),
        None => (String::new(), class_path.to_string()),
    };
    Ok(Some((oid, module, name)))
}

/// Dict keys written as `"@ns:<base64>"` (NUL bytes on the PG paths, or a genuine
/// key starting with `@ns:`) decode back through the shared reader in `json.rs`.
#[inline]
fn dict_key(key: &str) -> PyResult<std::borrow::Cow<'_, str>> {
    Ok(crate::json::decode_dict_key(key)?)
}

/// Decode the payload of an `@ns` marker.
#[inline]
fn decode_ns_marker(b64: &str) -> PyResult<String> {
    Ok(crate::json::decode_ns_marker(b64)?)
}

/// Expand a compact ZODB persistent ref from Py<PyAny>.
fn expand_compact_ref(ref_val: &Bound<'_, pyo3::PyAny>) -> PyResult<PickleValue> {
    // Oid only: "0000000000000003" -> (oid, None)
    if let Ok(hex_py) = ref_val.cast::<PyString>() {
        let oid = decode_oid_hex(hex_py.to_str()?)?;
        return Ok(PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ]))));
    }
    // Oid with class: ["0000000000000003", "module.Class"] -> (oid, Global)
    if let Ok(list) = ref_val.cast::<PyList>() {
        if let Some((oid, module, name)) = parse_compact_ref(list)? {
            return Ok(PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
                PickleValue::Bytes(oid),
                PickleValue::Global { module, name },
            ]))));
        }
    }
    // Everything else (bare oid as {"@b": ...}, weakref and multi-database lists,
    // any other structure): generic conversion under BINPERSID.
    let inner = pyobject_to_pickle_value(ref_val, false)?;
    Ok(PickleValue::PersistentRef(Box::new(inner)))
}

// ---------------------------------------------------------------------------
// Reverse: known type markers → PickleValue
// ---------------------------------------------------------------------------

fn try_typed_pydict_to_pickle_value(
    dict: &Bound<'_, PyDict>,
    expand_refs: bool,
) -> PyResult<Option<PickleValue>> {
    let py = dict.py();

    // @dt — datetime
    if let Some(v) = dict.get_item(intern!(py, "@dt"))? {
        if let Ok(iso) = v.extract::<String>() {
            let tz_obj = dict.get_item(intern!(py, "@tz"))?;
            return decode_datetime_from_pyobject(&iso, tz_obj.as_ref(), expand_refs).map(Some);
        }
    }

    // @date — date
    if let Some(v) = dict.get_item(intern!(py, "@date"))? {
        if let Ok(s) = v.extract::<String>() {
            return decode_date_from_str(&s).map(Some);
        }
    }

    // @time — time
    if let Some(v) = dict.get_item(intern!(py, "@time"))? {
        if let Ok(s) = v.extract::<String>() {
            let tz_obj = dict.get_item(intern!(py, "@tz"))?;
            return decode_time_from_pyobject(&s, tz_obj.as_ref(), expand_refs).map(Some);
        }
    }

    // @td — timedelta
    if let Some(v) = dict.get_item(intern!(py, "@td"))? {
        if let Ok(list) = v.cast::<PyList>() {
            if list.len() == 3 {
                let days: i64 = list.get_item(0)?.extract()?;
                let secs: i64 = list.get_item(1)?.extract()?;
                let us: i64 = list.get_item(2)?.extract()?;
                return Ok(Some(PickleValue::Reduce {
                    callable: Box::new(PickleValue::Global {
                        module: "datetime".into(),
                        name: "timedelta".into(),
                    }),
                    args: Box::new(PickleValue::Tuple(vec![
                        PickleValue::Int(days),
                        PickleValue::Int(secs),
                        PickleValue::Int(us),
                    ])),
                    dict_items: None,
                    list_items: None,
                    newobj: false,
                    state: None,
                }));
            }
        }
    }

    // @dec — Decimal
    if let Some(v) = dict.get_item(intern!(py, "@dec"))? {
        if let Ok(s) = v.extract::<String>() {
            return Ok(Some(PickleValue::Reduce {
                callable: Box::new(PickleValue::Global {
                    module: "decimal".into(),
                    name: "Decimal".into(),
                }),
                args: Box::new(PickleValue::Tuple(vec![PickleValue::String(s)])),
                dict_items: None,
                list_items: None,
                newobj: false,
                state: None,
            }));
        }
    }

    // @uuid — UUID
    if let Some(v) = dict.get_item(intern!(py, "@uuid"))? {
        if let Ok(s) = v.extract::<String>() {
            return decode_uuid_from_str(&s).map(Some);
        }
    }

    Ok(None)
}

fn decode_datetime_from_pyobject(
    iso: &str,
    tz_obj: Option<&Bound<'_, pyo3::PyAny>>,
    _expand_refs: bool,
) -> PyResult<PickleValue> {
    let (datetime_part, offset_part) = known_types::parse_iso_datetime(iso)?;
    let (year, month, day, hour, min, sec, us) = datetime_part;
    let dt_bytes = PickleValue::Bytes(known_types::encode_datetime_bytes(
        year, month, day, hour, min, sec, us,
    ));

    let tz_pickle = if let Some(tz_val) = tz_obj {
        Some(decode_tz_from_pyobject(tz_val)?)
    } else if let Some(offset_secs) = offset_part {
        Some(known_types::make_stdlib_timezone(offset_secs))
    } else {
        None
    };

    let args = if let Some(tz) = tz_pickle {
        PickleValue::Tuple(vec![dt_bytes, tz])
    } else {
        PickleValue::Tuple(vec![dt_bytes])
    };

    Ok(PickleValue::Reduce {
        callable: Box::new(PickleValue::Global {
            module: "datetime".into(),
            name: "datetime".into(),
        }),
        args: Box::new(args),
        dict_items: None,
        list_items: None,
        newobj: false,
        state: None,
    })
}

fn decode_date_from_str(s: &str) -> PyResult<PickleValue> {
    if s.len() < 10 {
        return Err(CodecError::InvalidData(format!("invalid date: {s}")).into());
    }
    let year: u16 = s[0..4]
        .parse()
        .map_err(|_| CodecError::InvalidData(format!("invalid year: {s}")))?;
    let month: u8 = s[5..7]
        .parse()
        .map_err(|_| CodecError::InvalidData(format!("invalid month: {s}")))?;
    let day: u8 = s[8..10]
        .parse()
        .map_err(|_| CodecError::InvalidData(format!("invalid day: {s}")))?;
    let bytes = vec![(year >> 8) as u8, (year & 0xff) as u8, month, day];
    Ok(PickleValue::Reduce {
        callable: Box::new(PickleValue::Global {
            module: "datetime".into(),
            name: "date".into(),
        }),
        args: Box::new(PickleValue::Tuple(vec![PickleValue::Bytes(bytes)])),
        dict_items: None,
        list_items: None,
        newobj: false,
        state: None,
    })
}

fn decode_time_from_pyobject(
    s: &str,
    tz_obj: Option<&Bound<'_, pyo3::PyAny>>,
    _expand_refs: bool,
) -> PyResult<PickleValue> {
    let (time_part, offset_part) = known_types::parse_iso_time(s)?;
    let (hour, min, sec, us) = time_part;
    let bytes = vec![
        hour,
        min,
        sec,
        ((us >> 16) & 0xff) as u8,
        ((us >> 8) & 0xff) as u8,
        (us & 0xff) as u8,
    ];

    let tz_pickle = if let Some(tz_val) = tz_obj {
        Some(decode_tz_from_pyobject(tz_val)?)
    } else if let Some(offset_secs) = offset_part {
        Some(known_types::make_stdlib_timezone(offset_secs))
    } else {
        None
    };

    let args = if let Some(tz) = tz_pickle {
        PickleValue::Tuple(vec![PickleValue::Bytes(bytes), tz])
    } else {
        PickleValue::Tuple(vec![PickleValue::Bytes(bytes)])
    };

    Ok(PickleValue::Reduce {
        callable: Box::new(PickleValue::Global {
            module: "datetime".into(),
            name: "time".into(),
        }),
        args: Box::new(args),
        dict_items: None,
        list_items: None,
        newobj: false,
        state: None,
    })
}

fn decode_uuid_from_str(s: &str) -> PyResult<PickleValue> {
    let hex: String = s.chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return Err(CodecError::InvalidData(format!("invalid UUID: {s}")).into());
    }
    let int_val = u128::from_str_radix(&hex, 16)
        .map_err(|_| CodecError::InvalidData(format!("invalid UUID hex: {s}")))?;
    let int_pickle = if int_val <= i64::MAX as u128 {
        PickleValue::Int(int_val as i64)
    } else {
        PickleValue::BigInt(num_bigint::BigInt::from(int_val))
    };
    Ok(PickleValue::Instance(Box::new(InstanceData {
        module: "uuid".into(),
        name: "UUID".into(),
        state: Box::new(PickleValue::Dict(vec![(
            PickleValue::String("int".into()),
            int_pickle,
        )])),
        dict_items: None,
        list_items: None,
        newobj: true,
    })))
}

/// Decode @tz Py<PyAny> back to a timezone PickleValue.
fn decode_tz_from_pyobject(tz_val: &Bound<'_, pyo3::PyAny>) -> PyResult<PickleValue> {
    if let Ok(tz_dict) = tz_val.cast::<PyDict>() {
        let py = tz_dict.py();
        // pytz: {"pytz": [...args], "name": "US/Eastern"}; ["UTC"] is pytz.UTC
        if let Some(pytz_args) = tz_dict.get_item(intern!(py, "pytz"))? {
            if let Ok(args_list) = pytz_args.cast::<PyList>() {
                let pickle_args: PyResult<Vec<PickleValue>> = args_list
                    .iter()
                    .map(|a| {
                        if let Ok(s) = a.extract::<String>() {
                            Ok(PickleValue::String(s))
                        } else if let Ok(i) = a.extract::<i64>() {
                            Ok(PickleValue::Int(i))
                        } else {
                            Err(CodecError::InvalidData("unsupported pytz arg".into()).into())
                        }
                    })
                    .collect();
                return Ok(known_types::make_pytz_timezone(pickle_args?));
            }
        }

        // zoneinfo: {"zoneinfo": "US/Eastern"}
        if let Some(key_val) = tz_dict.get_item(intern!(py, "zoneinfo"))? {
            if let Ok(key) = key_val.extract::<String>() {
                let inner_reduce = PickleValue::Reduce {
                    callable: Box::new(PickleValue::Global {
                        module: "builtins".into(),
                        name: "getattr".into(),
                    }),
                    args: Box::new(PickleValue::Tuple(vec![
                        PickleValue::Global {
                            module: "zoneinfo".into(),
                            name: "ZoneInfo".into(),
                        },
                        PickleValue::String("_unpickle".into()),
                    ])),
                    dict_items: None,
                    list_items: None,
                    newobj: false,
                    state: None,
                };
                return Ok(PickleValue::Reduce {
                    callable: Box::new(inner_reduce),
                    args: Box::new(PickleValue::Tuple(vec![
                        PickleValue::String(key),
                        PickleValue::Int(1),
                    ])),
                    dict_items: None,
                    list_items: None,
                    newobj: false,
                    state: None,
                });
            }
        }
    }

    Err(CodecError::InvalidData("unrecognized @tz format".to_string()).into())
}

// ---------------------------------------------------------------------------
// Reverse: BTree state from Py<PyAny>
// ---------------------------------------------------------------------------

/// Convert a BTree state Py<PyAny> back to nested tuple PickleValue.
pub fn btree_state_from_pyobject(
    info: &btrees::BTreeClassInfo,
    state_obj: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<PickleValue> {
    // null → None
    if state_obj.is_none() {
        return Ok(PickleValue::None);
    }

    let dict = match state_obj.cast::<PyDict>() {
        Ok(d) => d,
        // Not a dict — use generic decoder
        Err(_) => return pyobject_to_pickle_value(state_obj, expand_refs),
    };

    let py = dict.py();

    // @kv — map data
    if let Some(kv_val) = dict.get_item(intern!(py, "@kv"))? {
        let flat_data = decode_kv_from_pyobject(&kv_val, expand_refs)?;
        let next_ref = if let Some(next_val) = dict.get_item(intern!(py, "@next"))? {
            Some(pyobject_to_pickle_value(&next_val, expand_refs)?)
        } else {
            None
        };
        return Ok(btrees::wrap_flat_data(info, flat_data, next_ref)?);
    }

    // @ks — set data
    if let Some(ks_val) = dict.get_item(intern!(py, "@ks"))? {
        let flat_data = decode_keys_from_pyobject(&ks_val, expand_refs)?;
        let next_ref = if let Some(next_val) = dict.get_item(intern!(py, "@next"))? {
            Some(pyobject_to_pickle_value(&next_val, expand_refs)?)
        } else {
            None
        };
        return Ok(btrees::wrap_flat_data(info, flat_data, next_ref)?);
    }

    // @children + @first — large BTree
    if let Some(children_val) = dict.get_item(intern!(py, "@children"))? {
        let first_val = dict
            .get_item(intern!(py, "@first"))?
            .ok_or_else(|| CodecError::InvalidData("@children without @first".into()))?;
        if let Ok(children_list) = children_val.cast::<PyList>() {
            let children: PyResult<Vec<PickleValue>> = children_list
                .iter()
                .map(|item| pyobject_to_pickle_value(&item, expand_refs))
                .collect();
            let children_tuple = PickleValue::Tuple(children?);
            let firstbucket = pyobject_to_pickle_value(&first_val, expand_refs)?;
            return Ok(PickleValue::Tuple(vec![children_tuple, firstbucket]));
        }
    }

    // Fallback
    pyobject_to_pickle_value(state_obj, expand_refs)
}

fn decode_kv_from_pyobject(
    val: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<Vec<PickleValue>> {
    let list = val.cast::<PyList>()?;
    let mut flat = Vec::with_capacity(list.len() * 2);
    for pair_obj in list.iter() {
        let pair = pair_obj.cast::<PyList>()?;
        if pair.len() != 2 {
            return Err(CodecError::InvalidData("@kv pair must have 2 elements".into()).into());
        }
        flat.push(pyobject_to_pickle_value(&pair.get_item(0)?, expand_refs)?);
        flat.push(pyobject_to_pickle_value(&pair.get_item(1)?, expand_refs)?);
    }
    Ok(flat)
}

fn decode_keys_from_pyobject(
    val: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<Vec<PickleValue>> {
    let list = val.cast::<PyList>()?;
    list.iter()
        .map(|item| pyobject_to_pickle_value(&item, expand_refs))
        .collect()
}

// ---------------------------------------------------------------------------
// Direct encoder: Py<PyAny> → pickle bytes (bypasses PickleValue allocation)
// ---------------------------------------------------------------------------

/// Encode a Py<PyAny> directly to pickle bytes with PROTO 2 framing.
/// Used by `dict_to_pickle`.
pub fn encode_pyobject_as_pickle(
    obj: &Bound<'_, pyo3::PyAny>,
    expand_refs: bool,
) -> PyResult<Vec<u8>> {
    let mut buf = Vec::with_capacity(256);
    buf.push(PROTO);
    buf.push(2);
    encode_pyobject_to_pickle(obj, &mut buf, expand_refs)?;
    buf.push(STOP);
    Ok(buf)
}

// Thread-local reusable buffer for encode_zodb_record_direct.
// Avoids repeated Vec allocation + growth across calls — the buffer
// retains its capacity from previous calls, so subsequent encodes
// skip the initial growth phase.
thread_local! {
    static ENCODE_BUF: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
    // Cache of class pickle bytes per (module, name) pair: at most 32 entries,
    // move-to-front on a hit, the least recently used entry evicted. A Plone
    // site has well over a hundred persistent classes (182 on a real one), but
    // access is heavily skewed, so hot classes sit near the front and the
    // worst case (every lookup a miss) stays bounded.
    static CLASS_PICKLE_CACHE: std::cell::RefCell<Vec<(String, String, Vec<u8>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Run `f` on the thread-local encode buffer. If it is already borrowed (an
/// `encode_zodb_record` re-entered from Python code that runs inside an outer
/// encode) `f` gets a fresh local buffer instead of a panic (#25).
fn with_encode_buf<R>(f: impl FnOnce(&mut Vec<u8>) -> R) -> R {
    ENCODE_BUF.with(|cell| match cell.try_borrow_mut() {
        Ok(mut buf) => f(&mut buf),
        Err(_) => f(&mut Vec::new()),
    })
}

/// Same for the class pickle cache: a re-entrant call works on an empty cache.
fn with_class_cache<R>(f: impl FnOnce(&mut Vec<(String, String, Vec<u8>)>) -> R) -> R {
    CLASS_PICKLE_CACHE.with(|cell| match cell.try_borrow_mut() {
        Ok(mut cache) => f(&mut cache),
        Err(_) => f(&mut Vec::new()),
    })
}

/// Build the class pickle bytes for a ZODB record: PROTO 2 + ((module, name), None) + STOP.
/// This is the format produced by ZODB's PersistentPickler and expected
/// by ZODB's standard unpickling (ObjectReader and zodb_unpickle).
pub(crate) fn build_class_pickle(module: &str, name: &str) -> Vec<u8> {
    let cap = 8 + (5 + module.len()) + (5 + name.len());
    let mut buf = Vec::with_capacity(cap);
    buf.extend_from_slice(&[PROTO, 2]);
    write_string(&mut buf, module);
    write_string(&mut buf, name);
    buf.push(TUPLE2); // inner tuple: (module, name)
    buf.push(NONE);
    buf.push(TUPLE2); // outer tuple: ((module, name), None)
    buf.push(STOP);
    buf
}

pub fn encode_zodb_record_direct(
    py: Python<'_>,
    module: &str,
    name: &str,
    state_obj: &Bound<'_, pyo3::PyAny>,
) -> PyResult<Py<PyBytes>> {
    with_encode_buf(|buf| {
        buf.clear(); // keep capacity from previous calls

        let btree_info = btrees::classify_btree(module, name);

        // Class pickle: use cached bytes (identical for all records of same class)
        with_class_cache(|cache| {
            if let Some(pos) = cache.iter().position(|(m, n, _)| m == module && n == name) {
                buf.extend_from_slice(&cache[pos].2);
                // Move-to-front: hot classes stay at the head of the scan.
                if pos > 0 {
                    cache[..=pos].rotate_right(1);
                }
            } else {
                let bytes = build_class_pickle(module, name);
                buf.extend_from_slice(&bytes);
                if cache.len() >= 32 {
                    cache.pop();
                }
                cache.insert(0, (module.to_string(), name.to_string(), bytes));
            }
        });

        // State pickle: PROTO 2 + state opcodes + STOP
        buf.extend_from_slice(&[PROTO, 2]);
        if let Some(info) = btree_info {
            encode_btree_state_to_pickle(&info, state_obj, buf, true)?;
        } else {
            encode_pyobject_to_pickle(state_obj, buf, true)?;
        }
        buf.push(STOP);

        let bytes: Py<PyBytes> = PyBytes::new(py, buf).into();
        if buf.capacity() > MAX_RETAINED_CAPACITY {
            // one huge record must not pin its buffer for the thread's lifetime
            *buf = Vec::new();
        }
        Ok(bytes)
    })
}

/// Write a Py<PyAny> as pickle opcodes into the buffer (no PROTO/STOP framing).
/// Handles common types directly; falls back to PickleValue for complex markers.
pub fn encode_pyobject_to_pickle(
    obj: &Bound<'_, pyo3::PyAny>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    // String: borrow &str from Python, write directly (zero-copy)
    if obj.is_instance_of::<PyString>() {
        let s = obj.cast::<PyString>()?.to_str()?;
        write_string(buf, s);
        return Ok(());
    }

    // Dict: handle markers or write plain dict
    if obj.is_instance_of::<PyDict>() {
        let dict = obj.cast::<PyDict>()?;
        let _depth = DepthGuard::enter()?;
        return encode_pydict_to_pickle(dict, buf, expand_refs);
    }

    // None
    if obj.is_none() {
        buf.push(NONE);
        return Ok(());
    }

    // Bool before Int (bool is subclass of int in Python)
    if obj.is_instance_of::<PyBool>() {
        buf.push(if obj.extract::<bool>()? {
            NEWTRUE
        } else {
            NEWFALSE
        });
        return Ok(());
    }

    // Int (values beyond i64 go through the PickleValue path as LONG1/LONG4)
    if obj.is_instance_of::<PyInt>() {
        match int_to_pickle_value(obj)? {
            PickleValue::Int(i) => write_int(buf, i),
            big => encode_value_into(&big, buf)?,
        }
        return Ok(());
    }

    // Float
    if obj.is_instance_of::<PyFloat>() {
        let f: f64 = obj.extract()?;
        buf.push(BINFLOAT);
        buf.extend_from_slice(&f.to_be_bytes());
        return Ok(());
    }

    // List
    if obj.is_instance_of::<PyList>() {
        let list = obj.cast::<PyList>()?;
        let _depth = DepthGuard::enter()?;
        buf.push(EMPTY_LIST);
        if !list.is_empty() {
            buf.push(MARK);
            for item in list.iter() {
                encode_pyobject_to_pickle(&item, buf, expand_refs)?;
            }
            buf.push(APPENDS);
        }
        return Ok(());
    }

    // Fallback: convert to PickleValue first, then encode
    let pv = pyobject_to_pickle_value(obj, expand_refs)?;
    encode_value_into(&pv, buf)?;
    Ok(())
}

/// Write a PyDict as pickle opcodes with marker detection.
fn encode_pydict_to_pickle(
    dict: &Bound<'_, PyDict>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    let len = dict.len();

    // Fast path: no marker dict has more than 5 keys (#32)
    if len > 5 {
        return encode_plain_dict_to_pickle(dict, buf, expand_refs);
    }

    if len == 0 {
        buf.push(EMPTY_DICT);
        return Ok(());
    }

    // Single-key fast path for markers
    if len == 1 {
        let (k, v) = dict.iter().next().unwrap();
        if let Ok(s) = k.cast::<PyString>() {
            if let Ok(key) = s.to_str() {
                if key.starts_with('@') {
                    if try_encode_marker_to_pickle(key, &v, buf, expand_refs)? {
                        return Ok(());
                    }
                }
                // Non-marker single key or unrecognized marker value
                buf.push(EMPTY_DICT);
                buf.push(MARK);
                write_string(buf, &dict_key(key)?);
                encode_pyobject_to_pickle(&v, buf, expand_refs)?;
                buf.push(SETITEMS);
                return Ok(());
            }
        }
        // Non-string key: fallback
        let pv = pydict_to_pickle_value(dict, expand_refs)?;
        encode_value_into(&pv, buf)?;
        return Ok(());
    }

    // 2-4 key dicts: check for @cls directly via hash lookup (cheaper than
    // iterating all keys across the Python/Rust boundary).
    let py = dict.py();

    if let Some(cls_val) = dict.get_item(intern!(py, "@cls"))? {
        if let Ok(cls_list) = cls_val.cast::<PyList>() {
            if cls_list.len() == 2 {
                let item0 = cls_list.get_item(0)?;
                let item1 = cls_list.get_item(1)?;
                if let (Ok(mod_py), Ok(name_py)) = (
                    item0.cast::<PyString>(),
                    item1.cast::<PyString>(),
                ) {
                    let module = mod_py.to_str()?;
                    let name = name_py.to_str()?;

                    // Instances with SETITEMS/APPENDS data or the REDUCE kind (#32) need the
                    // PickleValue path, which emits items before BUILD like CPython does.
                    // Only a 3- to 5-key dict can carry them; skip the lookups otherwise.
                    if len > 2
                        && (dict.get_item(intern!(py, "@items"))?.is_some()
                            || dict.get_item(intern!(py, "@appends"))?.is_some()
                            || dict.get_item(intern!(py, "@newobj"))?.is_some())
                    {
                        let pv = pydict_to_pickle_value(dict, expand_refs)?;
                        encode_value_into(&pv, buf)?;
                        return Ok(());
                    }

                    if let Some(state_val) = dict.get_item(intern!(py, "@s"))? {
                        // NEWOBJ with constructor args is stored as {"@args": ..., "@state": ...}
                        // and needs the PickleValue path (#12).
                        if is_args_state_dict(&state_val)? {
                            let pv = pydict_to_pickle_value(dict, expand_refs)?;
                            encode_value_into(&pv, buf)?;
                            return Ok(());
                        }
                        // Instance: GLOBAL module\nname\n EMPTY_TUPLE NEWOBJ state BUILD
                        write_global(buf, module, name);
                        buf.push(EMPTY_TUPLE);
                        buf.push(NEWOBJ);

                        if let Some(info) = btrees::classify_btree(module, name) {
                            encode_btree_state_to_pickle(&info, &state_val, buf, expand_refs)?;
                        } else {
                            encode_pyobject_to_pickle(&state_val, buf, expand_refs)?;
                        }
                        buf.push(BUILD);
                        return Ok(());
                    }
                    // @cls with other keys but no @s: let the PickleValue path decide
                    // (it rejects @items/@appends without an instance state).
                    if len > 1 {
                        let pv = pydict_to_pickle_value(dict, expand_refs)?;
                        encode_value_into(&pv, buf)?;
                        return Ok(());
                    }
                    // @cls alone → GLOBAL
                    write_global(buf, module, name);
                    return Ok(());
                }
            }
        }
        // @cls present but malformed — fall back to PickleValue path
        let pv = pydict_to_pickle_value(dict, expand_refs)?;
        encode_value_into(&pv, buf)?;
        return Ok(());
    }

    // Check for 2-key @dt+@tz / @time+@tz (datetime or time with a named
    // timezone, or with pytz.UTC). Keyed on @tz, so a plain 2-key dict costs
    // one lookup on this hot path.
    if len == 2 {
        if let Some(tz_obj) = dict.get_item(intern!(py, "@tz"))? {
            if let Some(dt_val) = dict.get_item(intern!(py, "@dt"))? {
                if let Ok(iso) = dt_val.extract::<String>() {
                    let pv = decode_datetime_from_pyobject(&iso, Some(&tz_obj), expand_refs)?;
                    encode_value_into(&pv, buf)?;
                    return Ok(());
                }
            }
            if let Some(time_val) = dict.get_item(intern!(py, "@time"))? {
                if let Ok(s) = time_val.extract::<String>() {
                    let pv = decode_time_from_pyobject(&s, Some(&tz_obj), expand_refs)?;
                    encode_value_into(&pv, buf)?;
                    return Ok(());
                }
            }
        }
    }

    // No @cls, no typed marker → plain dict (most common case for nested non-marker dicts)
    encode_plain_dict_to_pickle(dict, buf, expand_refs)
}

/// True for the stored shape of a NEWOBJ instance with constructor args:
/// a two-key dict `{"@args": ..., "@state": ...}` (#12).
fn is_args_state_dict(v: &Bound<'_, pyo3::PyAny>) -> PyResult<bool> {
    let Ok(d) = v.cast::<PyDict>() else {
        return Ok(false);
    };
    if d.len() != 2 {
        return Ok(false);
    }
    let py = d.py();
    Ok(d.get_item(intern!(py, "@args"))?.is_some() && d.get_item(intern!(py, "@state"))?.is_some())
}

/// Write a plain dict (no markers) directly to pickle buffer.
#[inline]
fn encode_plain_dict_to_pickle(
    dict: &Bound<'_, PyDict>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    buf.push(EMPTY_DICT);
    if !dict.is_empty() {
        buf.push(MARK);
        for (k, v) in dict {
            // Optimistically assume string keys (>99% in ZODB)
            if let Ok(s) = k.cast::<PyString>() {
                if let Ok(key_str) = s.to_str() {
                    write_string(buf, &dict_key(key_str)?);
                    encode_pyobject_to_pickle(&v, buf, expand_refs)?;
                    continue;
                }
            }
            // Non-string key: fallback to PickleValue for this key
            let k_pv = pyobject_to_pickle_value(&k, expand_refs)?;
            encode_value_into(&k_pv, buf)?;
            encode_pyobject_to_pickle(&v, buf, expand_refs)?;
        }
        buf.push(SETITEMS);
    }
    Ok(())
}

/// Write a fixed-offset timezone as inline REDUCE opcodes.
/// After this, the timezone object is on the pickle stack.
/// Pattern: GLOBAL datetime.timezone( GLOBAL datetime.timedelta(0, offset, 0) )
#[inline]
fn write_stdlib_timezone_inline(buf: &mut Vec<u8>, offset_seconds: i64) {
    write_global(buf, "datetime", "timezone");
    write_global(buf, "datetime", "timedelta");
    write_int(buf, 0);
    write_int(buf, offset_seconds);
    write_int(buf, 0);
    buf.push(TUPLE3);
    buf.push(REDUCE); // → timedelta on stack
    buf.push(TUPLE1); // → (timedelta,) on stack
    buf.push(REDUCE); // → timezone on stack
}

/// Try to encode a single-key marker dict directly to pickle.
/// Returns true if the marker was handled.
fn try_encode_marker_to_pickle(
    key: &str,
    v: &Bound<'_, pyo3::PyAny>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<bool> {
    match key {
        "@inst" => {
            // anonymous instance: defer to the PickleValue encoder like the other complex markers
            let pv = PickleValue::Instance(Box::new(InstanceData {
                module: String::new(),
                name: String::new(),
                state: Box::new(pyobject_to_pickle_value(v, expand_refs)?),
                dict_items: None,
                list_items: None,
                newobj: true,
            }));
            encode_value_into(&pv, buf)?;
            Ok(true)
        }
        "@ref" => {
            if expand_refs {
                // Oid only: "0000000000000003" -> (oid, None) BINPERSID
                if let Ok(hex_py) = v.cast::<PyString>() {
                    let oid = decode_oid_hex(hex_py.to_str()?)?;
                    write_bytes_val(buf, &oid);
                    buf.push(NONE);
                    buf.push(TUPLE2);
                    buf.push(BINPERSID);
                    return Ok(true);
                }
                // Oid with class: ["0000000000000003", "module.Class"] -> (oid, Global) BINPERSID
                if let Ok(list) = v.cast::<PyList>() {
                    if let Some((oid, module, name)) = parse_compact_ref(list)? {
                        write_bytes_val(buf, &oid);
                        write_global(buf, &module, &name);
                        buf.push(TUPLE2);
                        buf.push(BINPERSID);
                        return Ok(true);
                    }
                }
                // Anything else (bare oid, weakref / multi-database lists): generic
                let pv = expand_compact_ref(v)?;
                encode_value_into(&pv, buf)?;
                Ok(true)
            } else {
                // Non-expanding: encode inner value + BINPERSID
                encode_pyobject_to_pickle(v, buf, expand_refs)?;
                buf.push(BINPERSID);
                Ok(true)
            }
        }
        "@t" => {
            if let Ok(list) = v.cast::<PyList>() {
                let n = list.len();
                match n {
                    0 => buf.push(EMPTY_TUPLE),
                    1 => {
                        encode_pyobject_to_pickle(&list.get_item(0)?, buf, expand_refs)?;
                        buf.push(TUPLE1);
                    }
                    2 => {
                        encode_pyobject_to_pickle(&list.get_item(0)?, buf, expand_refs)?;
                        encode_pyobject_to_pickle(&list.get_item(1)?, buf, expand_refs)?;
                        buf.push(TUPLE2);
                    }
                    3 => {
                        encode_pyobject_to_pickle(&list.get_item(0)?, buf, expand_refs)?;
                        encode_pyobject_to_pickle(&list.get_item(1)?, buf, expand_refs)?;
                        encode_pyobject_to_pickle(&list.get_item(2)?, buf, expand_refs)?;
                        buf.push(TUPLE3);
                    }
                    _ => {
                        buf.push(MARK);
                        for item in list.iter() {
                            encode_pyobject_to_pickle(&item, buf, expand_refs)?;
                        }
                        buf.push(TUPLE);
                    }
                }
                return Ok(true);
            }
            Ok(false)
        }
        "@b" => {
            if let Ok(s) = v.cast::<PyString>() {
                if let Ok(b64_str) = s.to_str() {
                    let bytes = BASE64
                        .decode(b64_str)
                        .map_err(|e| CodecError::Json(format!("base64 decode: {e}")))?;
                    write_bytes_val(buf, &bytes);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "@cls" => {
            if let Ok(cls_list) = v.cast::<PyList>() {
                if cls_list.len() == 2 {
                    let item0 = cls_list.get_item(0)?;
                    let item1 = cls_list.get_item(1)?;
                    if let (Ok(mod_py), Ok(name_py)) = (
                        item0.cast::<PyString>(),
                        item1.cast::<PyString>(),
                    ) {
                        let module = mod_py.to_str()?;
                        let name = name_py.to_str()?;
                        write_global(buf, module, name);
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        // --- Direct opcode encoding for known type markers ---
        // These skip PickleValue intermediate, writing pickle opcodes directly.
        "@dt" => {
            if let Ok(s) = v.cast::<PyString>() {
                if let Ok(iso) = s.to_str() {
                    let (dt_part, offset_part) = known_types::parse_iso_datetime(iso)?;
                    let (year, month, day, hour, min, sec, us) = dt_part;
                    let dt_bytes =
                        known_types::encode_datetime_bytes(year, month, day, hour, min, sec, us);

                    write_global(buf, "datetime", "datetime");
                    write_bytes_val(buf, &dt_bytes);

                    if let Some(offset_secs) = offset_part {
                        write_stdlib_timezone_inline(buf, offset_secs);
                        buf.push(TUPLE2);
                    } else {
                        buf.push(TUPLE1);
                    }
                    buf.push(REDUCE);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "@date" => {
            if let Ok(s) = v.cast::<PyString>() {
                if let Ok(date_str) = s.to_str() {
                    if date_str.len() >= 10 {
                        let year: u16 = date_str[0..4].parse().map_err(|_| {
                            CodecError::InvalidData(format!("bad year: {date_str}"))
                        })?;
                        let month: u8 = date_str[5..7].parse().map_err(|_| {
                            CodecError::InvalidData(format!("bad month: {date_str}"))
                        })?;
                        let day: u8 = date_str[8..10].parse().map_err(|_| {
                            CodecError::InvalidData(format!("bad day: {date_str}"))
                        })?;
                        let bytes =
                            [(year >> 8) as u8, (year & 0xff) as u8, month, day];

                        write_global(buf, "datetime", "date");
                        write_bytes_val(buf, &bytes);
                        buf.push(TUPLE1);
                        buf.push(REDUCE);
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        }
        "@time" => {
            if let Ok(s) = v.cast::<PyString>() {
                if let Ok(time_str) = s.to_str() {
                    let (time_part, offset_part) = known_types::parse_iso_time(time_str)?;
                    let (hour, min, sec, us) = time_part;
                    let bytes = [
                        hour,
                        min,
                        sec,
                        ((us >> 16) & 0xff) as u8,
                        ((us >> 8) & 0xff) as u8,
                        (us & 0xff) as u8,
                    ];

                    write_global(buf, "datetime", "time");
                    write_bytes_val(buf, &bytes);

                    if let Some(offset_secs) = offset_part {
                        write_stdlib_timezone_inline(buf, offset_secs);
                        buf.push(TUPLE2);
                    } else {
                        buf.push(TUPLE1);
                    }
                    buf.push(REDUCE);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "@td" => {
            if let Ok(list) = v.cast::<PyList>() {
                if list.len() == 3 {
                    let days: i64 = list.get_item(0)?.extract()?;
                    let secs: i64 = list.get_item(1)?.extract()?;
                    let us: i64 = list.get_item(2)?.extract()?;

                    write_global(buf, "datetime", "timedelta");
                    write_int(buf, days);
                    write_int(buf, secs);
                    write_int(buf, us);
                    buf.push(TUPLE3);
                    buf.push(REDUCE);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        "@ns" => {
            // String with NUL bytes, base64-encoded by the PG decode paths
            if let Ok(s) = v.cast::<PyString>() {
                write_string(buf, &decode_ns_marker(s.to_str()?)?);
                return Ok(true);
            }
            Ok(false)
        }
        "@dec" => {
            if let Ok(s) = v.cast::<PyString>() {
                if let Ok(dec_str) = s.to_str() {
                    write_global(buf, "decimal", "Decimal");
                    write_string(buf, dec_str);
                    buf.push(TUPLE1);
                    buf.push(REDUCE);
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => {
            // Remaining single-key markers (@uuid, @pkl, @reduce, @bi, @d,
            // @set, @fset, @inst): fall back to PickleValue conversion + encode
            let py = v.py();
            let pv =
                if let Some(pv) = try_decode_single_key_marker(py, key, v, expand_refs)? {
                    pv
                } else {
                    // Unrecognized marker: encode as plain dict
                    let val_pv = pyobject_to_pickle_value(v, expand_refs)?;
                    PickleValue::Dict(vec![(PickleValue::String(dict_key(key)?.into_owned()), val_pv)])
                };
            encode_value_into(&pv, buf)?;
            Ok(true)
        }
    }
}

/// Encode BTree state Py<PyAny> directly to pickle opcodes.
pub fn encode_btree_state_to_pickle(
    info: &btrees::BTreeClassInfo,
    state_obj: &Bound<'_, pyo3::PyAny>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    // None → NONE
    if state_obj.is_none() {
        buf.push(NONE);
        return Ok(());
    }

    let dict = match state_obj.cast::<PyDict>() {
        Ok(d) => d,
        Err(_) => {
            // Not a dict — generic encode (e.g., scalar for BTrees.Length)
            encode_pyobject_to_pickle(state_obj, buf, expand_refs)?;
            return Ok(());
        }
    };

    let py = dict.py();

    // @kv — map data
    if let Some(kv_val) = dict.get_item(intern!(py, "@kv"))? {
        if let Ok(kv_list) = kv_val.cast::<PyList>() {
            let next_val = dict.get_item(intern!(py, "@next"))?;

            // Write flat data tuple: MARK k1 v1 k2 v2 ... TUPLE (or TUPLE2 etc.)
            encode_flat_kv_tuple(kv_list, buf, expand_refs)?;

            // Wrap with appropriate nesting
            match info.kind {
                btrees::BTreeNodeKind::BTree | btrees::BTreeNodeKind::TreeSet => {
                    // 4-level: (((data,),),)
                    buf.push(TUPLE1);
                    buf.push(TUPLE1);
                    buf.push(TUPLE1);
                }
                btrees::BTreeNodeKind::Bucket | btrees::BTreeNodeKind::Set => {
                    // 2-level: (data,) or (data, next_ref)
                    if let Some(next) = next_val {
                        encode_pyobject_to_pickle(&next, buf, expand_refs)?;
                        buf.push(TUPLE2);
                    } else {
                        buf.push(TUPLE1);
                    }
                }
            }
            return Ok(());
        }
    }

    // @ks — set data
    if let Some(ks_val) = dict.get_item(intern!(py, "@ks"))? {
        if let Ok(ks_list) = ks_val.cast::<PyList>() {
            let next_val = dict.get_item(intern!(py, "@next"))?;

            encode_flat_keys_tuple(ks_list, buf, expand_refs)?;

            match info.kind {
                btrees::BTreeNodeKind::BTree | btrees::BTreeNodeKind::TreeSet => {
                    buf.push(TUPLE1);
                    buf.push(TUPLE1);
                    buf.push(TUPLE1);
                }
                btrees::BTreeNodeKind::Bucket | btrees::BTreeNodeKind::Set => {
                    if let Some(next) = next_val {
                        encode_pyobject_to_pickle(&next, buf, expand_refs)?;
                        buf.push(TUPLE2);
                    } else {
                        buf.push(TUPLE1);
                    }
                }
            }
            return Ok(());
        }
    }

    // @children + @first — large BTree
    if let Some(children_val) = dict.get_item(intern!(py, "@children"))? {
        let first_val = dict
            .get_item(intern!(py, "@first"))?
            .ok_or_else(|| CodecError::InvalidData("@children without @first".into()))?;
        if let Ok(children_list) = children_val.cast::<PyList>() {
            let n = children_list.len();
            match n {
                0 => buf.push(EMPTY_TUPLE),
                1 => {
                    encode_pyobject_to_pickle(&children_list.get_item(0)?, buf, expand_refs)?;
                    buf.push(TUPLE1);
                }
                2 => {
                    encode_pyobject_to_pickle(&children_list.get_item(0)?, buf, expand_refs)?;
                    encode_pyobject_to_pickle(&children_list.get_item(1)?, buf, expand_refs)?;
                    buf.push(TUPLE2);
                }
                3 => {
                    encode_pyobject_to_pickle(&children_list.get_item(0)?, buf, expand_refs)?;
                    encode_pyobject_to_pickle(&children_list.get_item(1)?, buf, expand_refs)?;
                    encode_pyobject_to_pickle(&children_list.get_item(2)?, buf, expand_refs)?;
                    buf.push(TUPLE3);
                }
                _ => {
                    buf.push(MARK);
                    for item in children_list.iter() {
                        encode_pyobject_to_pickle(&item, buf, expand_refs)?;
                    }
                    buf.push(TUPLE);
                }
            }
            // First bucket
            encode_pyobject_to_pickle(&first_val, buf, expand_refs)?;
            buf.push(TUPLE2);
            return Ok(());
        }
    }

    // Fallback: generic encode
    encode_pyobject_to_pickle(state_obj, buf, expand_refs)?;
    Ok(())
}

/// Write @kv pairs as a flat tuple: MARK k1 v1 k2 v2 ... TUPLE
fn encode_flat_kv_tuple(
    kv_list: &Bound<'_, PyList>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    let n_pairs = kv_list.len();
    let n_items = n_pairs * 2;

    if n_items == 0 {
        buf.push(EMPTY_TUPLE);
        return Ok(());
    }

    if n_items > 3 {
        // Common path: OOBucket with many pairs
        buf.push(MARK);
        for pair_obj in kv_list.iter() {
            let pair = pair_obj.cast::<PyList>()?;
            encode_pyobject_to_pickle(&pair.get_item(0)?, buf, expand_refs)?;
            encode_pyobject_to_pickle(&pair.get_item(1)?, buf, expand_refs)?;
        }
        buf.push(TUPLE);
    } else {
        // 1 pair (2 items)
        for pair_obj in kv_list.iter() {
            let pair = pair_obj.cast::<PyList>()?;
            encode_pyobject_to_pickle(&pair.get_item(0)?, buf, expand_refs)?;
            encode_pyobject_to_pickle(&pair.get_item(1)?, buf, expand_refs)?;
        }
        match n_items {
            2 => buf.push(TUPLE2),
            3 => buf.push(TUPLE3),
            _ => {
                // Shouldn't happen (1 pair = 2 items minimum)
                buf.push(TUPLE1);
            }
        }
    }
    Ok(())
}

/// Write @ks keys as a flat tuple: MARK k1 k2 ... TUPLE
fn encode_flat_keys_tuple(
    ks_list: &Bound<'_, PyList>,
    buf: &mut Vec<u8>,
    expand_refs: bool,
) -> PyResult<()> {
    let n = ks_list.len();

    if n == 0 {
        buf.push(EMPTY_TUPLE);
        return Ok(());
    }

    if n > 3 {
        buf.push(MARK);
        for item in ks_list.iter() {
            encode_pyobject_to_pickle(&item, buf, expand_refs)?;
        }
        buf.push(TUPLE);
    } else {
        for item in ks_list.iter() {
            encode_pyobject_to_pickle(&item, buf, expand_refs)?;
        }
        match n {
            1 => buf.push(TUPLE1),
            2 => buf.push(TUPLE2),
            3 => buf.push(TUPLE3),
            _ => unreachable!(),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::encode_pickle;
    use crate::types::PickleValue;

    #[test]
    fn test_collect_refs_empty() {
        let val = PickleValue::Dict(vec![]);
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_collect_refs_persistent_ref() {
        // OID = 8 bytes big-endian for value 42
        let oid = vec![0, 0, 0, 0, 0, 0, 0, 42];
        let val = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ])));
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![42]);
    }

    #[test]
    fn test_collect_refs_nested_in_dict() {
        let oid1 = vec![0, 0, 0, 0, 0, 0, 0, 1];
        let oid2 = vec![0, 0, 0, 0, 0, 0, 0, 2];
        let ref1 = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid1),
            PickleValue::None,
        ])));
        let ref2 = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid2),
            PickleValue::None,
        ])));
        let val = PickleValue::Dict(vec![
            (PickleValue::String("a".to_string()), ref1),
            (PickleValue::String("b".to_string()), ref2),
        ]);
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![1, 2]);
    }

    #[test]
    fn test_collect_refs_in_list() {
        let oid = vec![0, 0, 0, 0, 0, 0, 0, 99];
        let pref = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ])));
        let val = PickleValue::List(vec![
            PickleValue::String("hello".to_string()),
            pref,
        ]);
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![99]);
    }

    #[test]
    fn test_collect_refs_skips_short_oid() {
        // Cross-database refs may have different OID lengths
        let oid = vec![1, 2, 3];  // Not 8 bytes → skip
        let val = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ])));
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_collect_refs_bare_oid() {
        // Classes with __getnewargs__ get a bare oid persistent id; referencesf counts it.
        let val = PickleValue::PersistentRef(Box::new(PickleValue::Bytes(vec![0, 0, 0, 0, 0, 0, 0, 7])));
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![7]);
    }

    #[test]
    fn test_collect_refs_skips_list_forms() {
        // ['w', (oid,)] weakref and ['m', (db, oid, klass)] multi-database ids are not local refs.
        let oid = PickleValue::Bytes(vec![0, 0, 0, 0, 0, 0, 0, 9]);
        let weak = PickleValue::PersistentRef(Box::new(PickleValue::List(vec![
            PickleValue::String("w".into()),
            PickleValue::Tuple(vec![oid.clone()]),
        ])));
        let multi = PickleValue::PersistentRef(Box::new(PickleValue::List(vec![
            PickleValue::String("m".into()),
            PickleValue::Tuple(vec![PickleValue::String("db".into()), oid, PickleValue::None]),
        ])));
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&PickleValue::List(vec![weak, multi]), &mut refs);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_collect_refs_in_instance() {
        let oid = vec![0, 0, 0, 0, 0, 0, 0, 7];
        let pref = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ])));
        let val = PickleValue::Instance(Box::new(InstanceData {
            module: "myapp".to_string(),
            name: "Obj".to_string(),
            state: Box::new(PickleValue::Dict(vec![
                (PickleValue::String("ref".to_string()), pref),
            ])),
            dict_items: None,
            list_items: None,
            newobj: true,
        }));
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![7]);
    }

    #[test]
    fn test_collect_refs_in_reduce() {
        let oid = vec![0, 0, 0, 0, 0, 0, 0, 5];
        let pref = PickleValue::PersistentRef(Box::new(PickleValue::Tuple(vec![
            PickleValue::Bytes(oid),
            PickleValue::None,
        ])));
        let val = PickleValue::Reduce {
            callable: Box::new(PickleValue::Global {
                module: "builtins".to_string(),
                name: "set".to_string(),
            }),
            args: Box::new(PickleValue::Tuple(vec![
                PickleValue::List(vec![pref]),
            ])),
            dict_items: None,
            list_items: None,
            newobj: false,
            state: None,
        };
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert_eq!(refs, vec![5]);
    }

    #[test]
    fn test_collect_refs_no_refs() {
        let val = PickleValue::Dict(vec![
            (PickleValue::String("title".to_string()), PickleValue::String("Hello".to_string())),
            (PickleValue::String("count".to_string()), PickleValue::Int(42)),
        ]);
        let mut refs = Vec::new();
        collect_refs_from_pickle_value(&val, &mut refs);
        assert!(refs.is_empty());
    }

    #[test]
    fn test_build_class_pickle_matches_pickle_value_encode() {
        // Verify that build_class_pickle produces identical bytes to the
        // PickleValue-based approach for various class names.
        // Note: build_class_pickle uses PROTO 2 (matching production encode),
        // encode_pickle uses PROTO 3. Both are valid; we compare after byte 1.
        let cases = vec![
            ("persistent.mapping", "PersistentMapping"),
            ("BTrees.OOBTree", "OOBTree"),
            ("BTrees.OOBTree", "OOBucket"),
            ("BTrees.Length", "Length"),
            ("myapp.models", "Article"),
            ("a", "B"),  // short names
            ("", ""),    // empty (edge case)
        ];

        for (module, name) in cases {
            let cached = build_class_pickle(module, name);

            // Build the same bytes via PickleValue + encode_pickle
            let class_val = PickleValue::Tuple(vec![
                PickleValue::Tuple(vec![
                    PickleValue::String(module.to_string()),
                    PickleValue::String(name.to_string()),
                ]),
                PickleValue::None,
            ]);
            let reference = encode_pickle(&class_val).unwrap();

            // Protocol byte differs (2 vs 3), rest must be identical
            assert_eq!(cached[0], PROTO);
            assert_eq!(cached[1], 2);
            assert_eq!(reference[1], 3);
            assert_eq!(
                &cached[2..], &reference[2..],
                "class pickle body mismatch for ({}, {})",
                module, name
            );
        }
    }

    #[test]
    fn test_build_class_pickle_starts_with_proto_ends_with_stop() {
        let bytes = build_class_pickle("mod", "Cls");
        assert_eq!(bytes[0], PROTO);
        assert_eq!(bytes[1], 2);
        assert_eq!(*bytes.last().unwrap(), STOP);
    }
}

#[cfg(test)]
mod reentrancy_tests {
    use super::{with_class_cache, with_encode_buf};

    #[test]
    fn nested_encode_buf_keeps_outer_content() {
        let (outer, inner) = with_encode_buf(|outer| {
            outer.clear();
            outer.extend_from_slice(b"outer");
            let inner = with_encode_buf(|inner| {
                inner.extend_from_slice(b"in");
                inner.to_vec()
            });
            (outer.to_vec(), inner)
        });
        assert_eq!(outer, b"outer");
        assert_eq!(inner, b"in");
    }

    #[test]
    fn nested_class_cache_does_not_panic() {
        with_class_cache(|outer| {
            outer.push(("m".to_string(), "C".to_string(), vec![1]));
            with_class_cache(|inner| assert!(inner.is_empty()));
            assert_eq!(outer.len(), 1);
        });
    }
}
