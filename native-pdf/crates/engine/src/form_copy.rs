//! Copy-on-write of a form XObject for one drawing: the copy gets its own object and resource name,
//! and the caller repoints that one `Do`; every other user keeps the original. Shared by the page
//! object editor and the text editors.
use pdfcraft_content::{Matrix, Op};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use sha2::{Digest, Sha256};

/// Stream keys the writer sets itself.
pub(crate) const STREAM_KEYS: [&[u8]; 3] = [b"Length", b"Filter", b"DecodeParms"];

/// A form copied for one drawing: its resource name, content digest and dictionary.
pub(crate) type FormCopy = (Vec<u8>, [u8; 32], Dict);

pub(crate) fn same_dict(a: &Dict, b: &Dict) -> bool {
    a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same_object(v, w)))
}

/// Equal as PDF objects: a writer prints the Real `0.0` as `0`, which reads back as an Int, and that is the same number.
fn same_object(a: &Object, b: &Object) -> bool {
    match (a, b) {
        (Object::Array(x), Object::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_object(p, q)),
        (Object::Dict(x), Object::Dict(y)) => same_dict(x, y),
        (Object::Int(_) | Object::Real(_), Object::Int(_) | Object::Real(_)) => a.as_f64() == b.as_f64(),
        _ => a == b,
    }
}

/// The dictionary at `key` of `parent` (resolved), empty when absent; `Err` when it is not one.
pub(crate) fn sub_dict(doc: &Document, parent: &Dict, key: &[u8]) -> Result<Dict, ()> {
    parent.get(key).map_or_else(|| Ok(Dict::new()), |v| doc.dict(v).ok_or(()))
}

/// A form dictionary without the keys the stream writer owns.
pub(crate) fn plain_dict(dict: &Dict) -> Dict {
    let mut clean = dict.clone();
    STREAM_KEYS.iter().for_each(|k| drop(clean.remove(k)));
    clean
}

/// Adds `data` as a new form with `dict` and names it in the `XObject` entry of `res`.
pub(crate) fn add_copy(doc: &mut Document, res: &mut Dict, dict: Dict, data: &[u8]) -> Result<FormCopy, ()> {
    let dict = plain_dict(&dict);
    let made = doc.add(Object::Stream(Stream::flate(dict.clone(), data)));
    let name = format!("DfvForm{}", made.num);
    let mut xo = sub_dict(doc, res, b"XObject")?;
    if xo.get(name.as_bytes()).is_some() {
        return Err(());
    }
    xo.set(name.as_bytes().to_vec(), Object::Ref(made));
    res.set(b"XObject".to_vec(), Object::Dict(xo));
    Ok((name.into_bytes(), Sha256::digest(data).into(), dict))
}

/// The copy named in `res` reads back with the dictionary and content it was written with.
pub(crate) fn check_copy(after: &Document, res: &Dict, (name, digest, dict): &FormCopy) -> Result<(), ()> {
    let xo = sub_dict(after, res, b"XObject")?;
    let raw = after.resolve(xo.get(name).ok_or(())?);
    let Object::Stream(stream) = &*raw else {
        return Err(());
    };
    let body = stream.decoded_within(1 << 24).map_err(|_| ())?;
    if !same_dict(&plain_dict(&stream.dict), dict) || &<[u8; 32]>::from(Sha256::digest(&body)) != digest {
        return Err(());
    }
    Ok(())
}

pub(crate) fn numbers<const N: usize>(doc: &Document, v: &Object) -> Option<[f64; N]> {
    let resolved = doc.resolve(v);
    let items = resolved.as_array().filter(|a| a.len() == N)?;
    let mut out = [0.; N];
    for (o, x) in out.iter_mut().zip(items) {
        *o = doc.resolve(x).as_f64().filter(|n| n.is_finite())?;
    }
    Some(out)
}
/// Numbers written in full precision: a scaled form or image matrix may be far from 1.
pub(crate) fn real(v: f64) -> Object {
    if v.fract() == 0. && v.abs() < 1e15 {
        Object::Int(v as i64)
    } else {
        Object::Real((v * 1e9).round() / 1e9)
    }
}
pub(crate) fn cm_op(m: Matrix) -> Op {
    Op::new("cm", m.0.map(real).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_whole_number_real_and_its_int_are_the_same_entry() {
        let entry = |items: Vec<Object>| {
            let mut d = Dict::new();
            d.set(b"BBox".to_vec(), Object::Array(items));
            d
        };
        let real = entry(vec![Object::Real(0.0), Object::Real(402.889)]);
        assert!(same_dict(&real, &entry(vec![Object::Int(0), Object::Real(402.889)])));
        assert!(!same_dict(&real, &entry(vec![Object::Int(1), Object::Real(402.889)])));
        assert!(!same_dict(&real, &entry(vec![Object::Int(0)])));
    }
}
