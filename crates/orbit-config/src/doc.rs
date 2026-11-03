//! JSON <-> Automerge mapping. JSON objects are Automerge maps, arrays are lists and
//! everything else is a scalar (strings are `Str` scalars, not text objects, so a
//! concurrent write to a string field is a whole-value conflict).

use automerge::transaction::Transactable;
use automerge::{ChangeHash, ObjId, ObjType, Prop, ReadDoc, ScalarValue, Value, ROOT};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use orbit_core::{EditOp, OrbitError};
use serde_json::{Map, Number, Value as Json};

pub(crate) fn scalar_to_json(s: &ScalarValue) -> Json {
    match s {
        ScalarValue::Bytes(b) => Json::String(B64.encode(b)),
        ScalarValue::Str(s) => Json::String(s.to_string()),
        ScalarValue::Int(i) => Json::Number((*i).into()),
        ScalarValue::Uint(u) => Json::Number((*u).into()),
        ScalarValue::F64(f) => Number::from_f64(*f).map(Json::Number).unwrap_or(Json::Null),
        ScalarValue::Counter(c) => Json::Number(i64::from(c).into()),
        ScalarValue::Timestamp(t) => Json::Number((*t).into()),
        ScalarValue::Boolean(b) => Json::Bool(*b),
        ScalarValue::Unknown { .. } | ScalarValue::Null => Json::Null,
    }
}

pub(crate) fn json_to_scalar(v: &Json) -> ScalarValue {
    match v {
        Json::Null => ScalarValue::Null,
        Json::Bool(b) => ScalarValue::Boolean(*b),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                ScalarValue::Int(i)
            } else if let Some(u) = n.as_u64() {
                ScalarValue::Uint(u)
            } else {
                ScalarValue::F64(n.as_f64().unwrap_or(0.0))
            }
        }
        Json::String(s) => ScalarValue::Str(s.as_str().into()),
        Json::Array(_) | Json::Object(_) => unreachable!("not a scalar"),
    }
}

/// Materialize a value (as returned by `get`/`get_all`) to JSON.
pub(crate) fn value_to_json<R: ReadDoc>(
    doc: &R,
    value: &Value<'_>,
    id: &ObjId,
    heads: Option<&[ChangeHash]>,
) -> Json {
    match value {
        Value::Object(_) => obj_to_json(doc, id, heads),
        Value::Scalar(s) => scalar_to_json(s),
    }
}

/// Materialize an object (map or list) to JSON, optionally as at `heads`.
pub(crate) fn obj_to_json<R: ReadDoc>(doc: &R, obj: &ObjId, heads: Option<&[ChangeHash]>) -> Json {
    match doc.object_type(obj) {
        Ok(ObjType::Map) | Ok(ObjType::Table) => {
            let keys: Vec<String> = match heads {
                Some(h) => doc.keys_at(obj, h).collect(),
                None => doc.keys(obj).collect(),
            };
            let mut out = Map::new();
            for k in keys {
                let got = match heads {
                    Some(h) => doc.get_at(obj, k.as_str(), h),
                    None => doc.get(obj, k.as_str()),
                };
                if let Ok(Some((v, id))) = got {
                    out.insert(k, value_to_json(doc, &v, &id, heads));
                }
            }
            Json::Object(out)
        }
        Ok(ObjType::List) => {
            let len = match heads {
                Some(h) => doc.length_at(obj, h),
                None => doc.length(obj),
            };
            let mut out = Vec::with_capacity(len);
            for i in 0..len {
                let got = match heads {
                    Some(h) => doc.get_at(obj, i, h),
                    None => doc.get(obj, i),
                };
                if let Ok(Some((v, id))) = got {
                    out.push(value_to_json(doc, &v, &id, heads));
                }
            }
            Json::Array(out)
        }
        Ok(ObjType::Text) => Json::String(doc.text(obj).unwrap_or_default()),
        Err(_) => Json::Null,
    }
}

/// Root as JSON at `heads` (`Some(&[])` is the empty document).
pub(crate) fn root_json<R: ReadDoc>(doc: &R, heads: Option<&[ChangeHash]>) -> Json {
    if let Some(h) = heads {
        if h.is_empty() {
            return Json::Object(Map::new());
        }
    }
    obj_to_json(doc, &ROOT, heads)
}

fn prop_for<R: ReadDoc>(doc: &R, obj: &ObjId, seg: &str) -> Result<Prop, OrbitError> {
    match doc.object_type(obj) {
        Ok(ObjType::List) => {
            let i: usize = seg
                .parse()
                .map_err(|_| OrbitError::invalid(format!("list index expected, got {seg:?}")))?;
            if i >= doc.length(obj) {
                return Err(OrbitError::invalid(format!("list index {i} out of range")));
            }
            Ok(Prop::Seq(i))
        }
        Ok(ObjType::Map) | Ok(ObjType::Table) => Ok(Prop::Map(seg.to_string())),
        _ => Err(OrbitError::invalid(format!("cannot descend into {seg:?}"))),
    }
}

/// Apply one edit op inside a transaction.
pub(crate) fn apply_op<T: Transactable + ReadDoc>(
    tx: &mut T,
    op: &EditOp,
) -> Result<(), OrbitError> {
    let am = |e: automerge::AutomergeError| OrbitError::internal(format!("automerge: {e}"));
    match op {
        EditOp::Set { path, value } => {
            let Some((last, parents)) = path.split_last() else {
                let Json::Object(m) = value else {
                    return Err(OrbitError::invalid("setting the root requires an object"));
                };
                return update_map(tx, &ROOT, m).map_err(am);
            };
            let mut obj = ROOT;
            for seg in parents {
                let prop = prop_for(tx, &obj, seg)?;
                // Descend into the current winner when it is a map (even if conflicted, so
                // its contents are kept); otherwise create the intermediate map.
                let existing = match tx.get(&obj, prop.clone()).map_err(am)? {
                    Some((Value::Object(ObjType::Map), id)) => Some(id),
                    _ => None,
                };
                obj = match existing {
                    Some(id) => id,
                    None => tx.put_object(&obj, prop, ObjType::Map).map_err(am)?,
                };
            }
            let prop = prop_for_set(tx, &obj, last)?;
            set_value(tx, &obj, prop, value).map_err(am)
        }
        EditOp::Delete { path } => {
            let Some((last, parents)) = path.split_last() else {
                return Err(OrbitError::invalid("cannot delete the root"));
            };
            let mut obj = ROOT;
            for seg in parents {
                let Ok(prop) = prop_for(tx, &obj, seg) else {
                    return Ok(());
                };
                match tx.get(&obj, prop).map_err(am)? {
                    Some((Value::Object(_), id)) => obj = id,
                    _ => return Ok(()),
                }
            }
            let Ok(prop) = prop_for(tx, &obj, last) else {
                return Ok(());
            };
            if tx.get(&obj, prop.clone()).map_err(am)?.is_some() {
                tx.delete(&obj, prop).map_err(am)?;
            }
            Ok(())
        }
    }
}

/// Like `prop_for` but allows appending to a list at index == len.
fn prop_for_set<R: ReadDoc>(doc: &R, obj: &ObjId, seg: &str) -> Result<Prop, OrbitError> {
    if let Ok(ObjType::List) = doc.object_type(obj) {
        let i: usize = seg
            .parse()
            .map_err(|_| OrbitError::invalid(format!("list index expected, got {seg:?}")))?;
        if i > doc.length(obj) {
            return Err(OrbitError::invalid(format!("list index {i} out of range")));
        }
        return Ok(Prop::Seq(i));
    }
    prop_for(doc, obj, seg)
}

/// Write `value` at `obj[prop]`, structurally: an object merges into an existing,
/// unconflicted map field by field (only differing leaves are written). A key with
/// concurrent values is always overwritten so the write supersedes all candidates.
fn set_value<T: Transactable + ReadDoc>(
    tx: &mut T,
    obj: &ObjId,
    prop: Prop,
    value: &Json,
) -> Result<(), automerge::AutomergeError> {
    // Appending to a list.
    if let Prop::Seq(i) = prop {
        if i == tx.length(obj) {
            return insert_value(tx, obj, i, value);
        }
    }
    let all = tx.get_all(obj, prop.clone())?;
    let single = if all.len() == 1 {
        all.into_iter().next()
    } else {
        None
    };
    match value {
        Json::Object(m) => {
            if let Some((Value::Object(ObjType::Map), id)) = &single {
                return update_map(tx, id, m);
            }
            let id = tx.put_object(obj, prop, ObjType::Map)?;
            fill_map(tx, &id, m)
        }
        Json::Array(a) => {
            if let Some((v @ Value::Object(ObjType::List), id)) = &single {
                if value_to_json(tx, v, id, None) == *value {
                    return Ok(());
                }
            }
            let id = tx.put_object(obj, prop, ObjType::List)?;
            fill_list(tx, &id, a)
        }
        scalar => {
            if let Some((Value::Scalar(s), _)) = &single {
                if scalar_to_json(s) == *scalar {
                    return Ok(());
                }
            }
            tx.put(obj, prop, json_to_scalar(scalar))
        }
    }
}

fn update_map<T: Transactable + ReadDoc>(
    tx: &mut T,
    id: &ObjId,
    m: &Map<String, Json>,
) -> Result<(), automerge::AutomergeError> {
    let stale: Vec<String> = tx.keys(id).filter(|k| !m.contains_key(k)).collect();
    for k in stale {
        tx.delete(id, k.as_str())?;
    }
    for (k, v) in m {
        set_value(tx, id, Prop::Map(k.clone()), v)?;
    }
    Ok(())
}

fn fill_map<T: Transactable>(
    tx: &mut T,
    id: &ObjId,
    m: &Map<String, Json>,
) -> Result<(), automerge::AutomergeError> {
    for (k, v) in m {
        match v {
            Json::Object(inner) => {
                let child = tx.put_object(id, k.as_str(), ObjType::Map)?;
                fill_map(tx, &child, inner)?;
            }
            Json::Array(inner) => {
                let child = tx.put_object(id, k.as_str(), ObjType::List)?;
                fill_list(tx, &child, inner)?;
            }
            s => tx.put(id, k.as_str(), json_to_scalar(s))?,
        }
    }
    Ok(())
}

fn fill_list<T: Transactable>(
    tx: &mut T,
    id: &ObjId,
    a: &[Json],
) -> Result<(), automerge::AutomergeError> {
    for (i, v) in a.iter().enumerate() {
        insert_value(tx, id, i, v)?;
    }
    Ok(())
}

fn insert_value<T: Transactable>(
    tx: &mut T,
    id: &ObjId,
    i: usize,
    v: &Json,
) -> Result<(), automerge::AutomergeError> {
    match v {
        Json::Object(inner) => {
            let child = tx.insert_object(id, i, ObjType::Map)?;
            fill_map(tx, &child, inner)
        }
        Json::Array(inner) => {
            let child = tx.insert_object(id, i, ObjType::List)?;
            fill_list(tx, &child, inner)
        }
        s => tx.insert(id, i, json_to_scalar(s)),
    }
}

/// One key with more than one concurrent value.
pub(crate) struct RawConflict {
    pub path: Vec<String>,
    pub winner: Json,
    /// (value, actor bytes)
    pub candidates: Vec<(Json, Vec<u8>)>,
}

/// Walk the current document and collect every key/index with concurrent values.
pub(crate) fn scan_conflicts<R: ReadDoc>(doc: &R) -> Vec<RawConflict> {
    let mut out = Vec::new();
    scan(doc, &ROOT, &mut Vec::new(), &mut out);
    out
}

fn scan<R: ReadDoc>(doc: &R, obj: &ObjId, path: &mut Vec<String>, out: &mut Vec<RawConflict>) {
    let props: Vec<Prop> = match doc.object_type(obj) {
        Ok(ObjType::Map) | Ok(ObjType::Table) => doc.keys(obj).map(Prop::Map).collect(),
        Ok(ObjType::List) => (0..doc.length(obj)).map(Prop::Seq).collect(),
        _ => return,
    };
    for prop in props {
        let seg = match &prop {
            Prop::Map(k) => k.clone(),
            Prop::Seq(i) => i.to_string(),
        };
        let Ok(all) = doc.get_all(obj, prop.clone()) else {
            continue;
        };
        path.push(seg);
        if all.len() > 1 {
            let winner = match doc.get(obj, prop.clone()) {
                Ok(Some((v, id))) => value_to_json(doc, &v, &id, None),
                _ => Json::Null,
            };
            let candidates = all
                .iter()
                .map(|(v, id)| {
                    let actor = match id {
                        ObjId::Id(_, actor, _) => actor.to_bytes().to_vec(),
                        ObjId::Root => vec![],
                    };
                    (value_to_json(doc, v, id, None), actor)
                })
                .collect();
            out.push(RawConflict {
                path: path.clone(),
                winner,
                candidates,
            });
        }
        if let Ok(Some((Value::Object(_), id))) = doc.get(obj, prop) {
            scan(doc, &id, path, out);
        }
        path.pop();
    }
}
