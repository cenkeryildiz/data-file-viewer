//! B1: read-only MATLAB v7.3 (HDF5) backend behind the same catalog/slice/children contract as Level 5.
//!
//! Decoding uses the pinned pure-Rust `hdf5-reader` (no libhdf5, no external links or files). The file is
//! read with positional reads, never memory-mapped. Every read is a hyperslab of the requested region, so
//! large variables are never densified; chunk and read budgets come from `Limits`.
use crate::body::{Source, fnv};
use crate::types::*;
use hdf5_reader::{
    Dataset, Datatype, H5Type, Hdf5File, OpenOptions, SliceInfo, SliceInfoElem,
    dtype_element_size, group::Group,
};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

const MAX_CHUNK_BYTES: usize = 64 << 20;
const CHUNK_CACHE_BYTES: usize = 32 << 20;
/// Most `#refs#` objects indexed for cell and struct-array dereferencing.
const MAX_REFS: usize = 1_000_000;

fn h5err(e: hdf5_reader::error::Error) -> Error {
    match e {
        hdf5_reader::error::Error::Io(io) => Error::Io(io),
        other => Error::Corrupt(format!(
            "The HDF5 structure of this v7.3 file could not be read: {other}"
        )),
    }
}

#[derive(Clone)]
enum Obj {
    Ds(Dataset),
    Gr(Group),
}

/// What a v7.3 object is, as MATLAB records it in attributes.
#[derive(Clone)]
struct Meta {
    info: Info,
    /// Struct arrays keep one reference dataset per field; scalar structs keep the values directly.
    struct_array: bool,
}

pub(crate) struct Mat73 {
    file: Hdf5File,
    lim: Limits,
    generation: u64,
    /// Root variables: name and whether the object is a group.
    vars: Vec<(String, bool)>,
    refs: OnceLock<std::result::Result<HashMap<u64, Obj>, String>>,
}

pub(crate) fn open(
    src: &Arc<Source>,
    lim: &Limits,
    head: &[u8],
) -> Result<(Mat73, Vec<crate::Entry>, u64)> {
    let options = OpenOptions::default()
        .with_max_chunk_bytes(MAX_CHUNK_BYTES)
        .with_max_read_bytes(usize::try_from(lim.variable_bytes).unwrap_or(usize::MAX))
        .with_chunk_cache_bytes(CHUNK_CACHE_BYTES);
    let file = match src.as_ref() {
        Source::File { path, .. } => Hdf5File::open_with_options(path, options),
        Source::Mem(bytes) => Hdf5File::from_vec_with_options(bytes.clone(), options),
    }
    .map_err(h5err)?;
    // Opened by path: the identity check after opening rejects a file replaced in between.
    src.check_current()?;
    let generation = fnv(src.fingerprint(), head);
    let root = file.root_group().map_err(h5err)?;
    let (groups, datasets) = root.member_names().map_err(h5err)?;
    let mut vars: Vec<(String, bool)> = groups
        .into_iter()
        .map(|n| (n, true))
        .chain(datasets.into_iter().map(|n| (n, false)))
        .filter(|(n, _)| !n.starts_with('#'))
        .collect();
    bound("variables", vars.len() as u128, lim.variables as u128)?;
    vars.sort_by(|a, b| a.0.cmp(&b.0));
    let m = Mat73 {
        file,
        lim: lim.clone(),
        generation,
        vars,
        refs: OnceLock::new(),
    };
    let mut entries = Vec::with_capacity(m.vars.len());
    for (i, (name, _)) in m.vars.iter().enumerate() {
        let obj = m.root(i)?;
        let mut info = m.meta(&obj)?.info;
        info.name = name.clone();
        entries.push(crate::Entry {
            node: Node {
                generation,
                variable: i,
                path: vec![],
            },
            info,
        });
    }
    Ok((m, entries, generation))
}

fn text_attr(attrs: &[hdf5_reader::Attribute], name: &str) -> Option<String> {
    attrs
        .iter()
        .find(|a| a.name == name)
        .and_then(|a| a.read_string().ok())
}
fn u64_attr(attrs: &[hdf5_reader::Attribute], name: &str) -> Option<u64> {
    let a = attrs.iter().find(|a| a.name == name)?;
    a.read_scalar::<u64>()
        .or_else(|_| a.read_scalar::<u32>().map(u64::from))
        .or_else(|_| a.read_scalar::<u8>().map(u64::from))
        .ok()
}

fn class_of(name: &str) -> Class {
    match name {
        "double" => Class::Double,
        "single" => Class::Single,
        "int8" => Class::Int8,
        "uint8" => Class::UInt8,
        "int16" => Class::Int16,
        "uint16" => Class::UInt16,
        "int32" => Class::Int32,
        "uint32" => Class::UInt32,
        "int64" => Class::Int64,
        "uint64" => Class::UInt64,
        "logical" => Class::Logical,
        "char" => Class::Char,
        "cell" => Class::Cell,
        "struct" => Class::Struct,
        "function_handle" => Class::FunctionHandle,
        _ => Class::Opaque,
    }
}

/// MATLAB dimensions are the HDF5 shape reversed (column-major), at least two.
fn mat_dims(shape: &[u64]) -> Vec<u64> {
    let mut d: Vec<u64> = shape.iter().rev().copied().collect();
    while d.len() < 2 {
        d.push(1);
    }
    d
}

fn is_reference(ds: &Dataset) -> bool {
    matches!(ds.dtype(), Datatype::Reference { .. })
}
fn is_complex(ds: &Dataset) -> bool {
    matches!(ds.dtype(), Datatype::Compound { fields, .. }
        if fields.iter().any(|f| f.name == "real") && fields.iter().any(|f| f.name == "imag"))
}

/// Object reference element: an address into the file.
#[derive(Clone, Copy)]
struct Ref(u64);
impl H5Type for Ref {
    fn hdf5_type() -> Datatype {
        Datatype::Reference {
            ref_type: hdf5_reader::ReferenceType::Object,
            size: 8,
        }
    }
    fn from_bytes(bytes: &[u8], dtype: &Datatype) -> hdf5_reader::error::Result<Self> {
        let n = match dtype {
            Datatype::Reference { size, .. } => (*size as usize).min(8),
            _ => 8,
        };
        let mut b = [0u8; 8];
        b[..n.min(bytes.len())].copy_from_slice(&bytes[..n.min(bytes.len())]);
        Ok(Ref(u64::from_le_bytes(b)))
    }
    fn element_size(dtype: &Datatype) -> usize {
        dtype_element_size(dtype).unwrap_or(8)
    }
}

/// `{real, imag}` compound element.
#[derive(Clone)]
struct Cx<T>(T, T);
impl<T: H5Type> H5Type for Cx<T> {
    fn hdf5_type() -> Datatype {
        T::hdf5_type()
    }
    fn from_bytes(bytes: &[u8], dtype: &Datatype) -> hdf5_reader::error::Result<Self> {
        let Datatype::Compound { fields, .. } = dtype else {
            return Err(hdf5_reader::error::Error::InvalidData(
                "complex value is not a compound".into(),
            ));
        };
        let part = |name: &str| -> hdf5_reader::error::Result<T> {
            let f = fields.iter().find(|f| f.name == name).ok_or_else(|| {
                hdf5_reader::error::Error::InvalidData(format!("complex value has no {name} part"))
            })?;
            let at = f.byte_offset as usize;
            T::from_bytes(bytes.get(at..).unwrap_or_default(), &f.datatype)
        };
        Ok(Cx(part("real")?, part("imag")?))
    }
    fn element_size(dtype: &Datatype) -> usize {
        dtype_element_size(dtype).unwrap_or(0)
    }
}

/// HDF5 selection for a one-based MATLAB region over a dataset whose MATLAB dims came from `mat_dims`.
fn selection(shape: &[u64], r: &Region) -> Result<SliceInfo> {
    let nd = shape.len();
    // MATLAB padding dimensions (beyond the HDF5 rank) must select their single index.
    if r.start
        .iter()
        .zip(&r.count)
        .skip(nd)
        .any(|(s, c)| *s != 1 || *c > 1)
    {
        return Err(Error::BadRequest(
            "The region lies outside the variable.".into(),
        ));
    }
    Ok(SliceInfo {
        selections: (0..nd)
            .map(|j| {
                let k = nd - 1 - j;
                let s = r.start[k] - 1;
                SliceInfoElem::Slice {
                    start: s,
                    end: s + r.count[k],
                    step: 1,
                }
            })
            .collect(),
    })
}

/// Same bounds as the Level-5 reader: one start/count per dimension, inside the variable, page-capped.
fn check_region(dims: &[u64], r: &Region, max_cells: u64) -> Result<u64> {
    let bad = |m: &str| Err(Error::BadRequest(m.into()));
    if r.start.len() != dims.len() || r.count.len() != dims.len() {
        return bad("The region needs one start and one count per dimension.");
    }
    let mut cells = 1u64;
    for (k, &dim) in dims.iter().enumerate() {
        let (s, c) = (r.start[k], r.count[k]);
        if s == 0 {
            return bad("Indices are one-based; a start of 0 is invalid.");
        }
        if dim == 0 {
            if s != 1 || c != 0 {
                return bad("An empty dimension requires start one and count zero.");
            }
            cells = 0;
            continue;
        }
        if c == 0 || s.checked_add(c - 1).is_none_or(|e| e > dim) {
            return bad("The region lies outside the variable.");
        }
        cells = cells.saturating_mul(c);
    }
    bound("slice cells", cells.into(), max_cells.into())?;
    Ok(cells)
}

macro_rules! numeric {
    ($ds:expr, $sel:expr, $complex:expr, $t:ty, $wrap:expr) => {{
        if $complex {
            let a = $ds.read_slice::<Cx<$t>>($sel).map_err(h5err)?;
            let (re, im): (Vec<_>, Vec<_>) = a
                .iter()
                .map(|c| ($wrap(c.0.clone()), $wrap(c.1.clone())))
                .unzip();
            (re, Some(im))
        } else {
            let a = $ds.read_slice::<$t>($sel).map_err(h5err)?;
            (a.iter().map(|v| $wrap(*v)).collect(), None)
        }
    }};
}

fn read_numeric(
    ds: &Dataset,
    sel: &SliceInfo,
    class: Class,
    complex: bool,
) -> Result<(Vec<Scalar>, Option<Vec<Scalar>>)> {
    Ok(match class {
        Class::Double => numeric!(ds, sel, complex, f64, Scalar::F64),
        Class::Single => numeric!(ds, sel, complex, f32, Scalar::F32),
        Class::Int8 => numeric!(ds, sel, complex, i8, |v: i8| Scalar::Int(v.into())),
        Class::Int16 => numeric!(ds, sel, complex, i16, |v: i16| Scalar::Int(v.into())),
        Class::Int32 => numeric!(ds, sel, complex, i32, |v: i32| Scalar::Int(v.into())),
        Class::Int64 => numeric!(ds, sel, complex, i64, Scalar::Int),
        Class::UInt8 => numeric!(ds, sel, complex, u8, |v: u8| Scalar::UInt(v.into())),
        Class::UInt16 => numeric!(ds, sel, complex, u16, |v: u16| Scalar::UInt(v.into())),
        Class::UInt32 => numeric!(ds, sel, complex, u32, |v: u32| Scalar::UInt(v.into())),
        Class::UInt64 => numeric!(ds, sel, complex, u64, Scalar::UInt),
        Class::Logical => numeric!(ds, sel, false, u8, |v: u8| Scalar::Bool(v != 0)),
        c => {
            return Err(Error::BadRequest(format!(
                "{} values are not numeric.",
                c.name()
            )));
        }
    })
}

/// One-based subscripts of zero-based column-major linear index `k`.
fn subscripts(mut k: u64, dims: &[u64]) -> String {
    let mut out = vec![];
    for d in dims {
        let d = (*d).max(1);
        out.push((k % d + 1).to_string());
        k /= d;
    }
    out.join(",")
}

impl Mat73 {
    fn root(&self, i: usize) -> Result<Obj> {
        let root = self.file.root_group().map_err(h5err)?;
        let (name, group) = &self.vars[i];
        Ok(if *group {
            Obj::Gr(root.group(name).map_err(h5err)?)
        } else {
            Obj::Ds(root.dataset(name).map_err(h5err)?)
        })
    }

    fn meta(&self, obj: &Obj) -> Result<Meta> {
        let (attrs, name) = match obj {
            Obj::Ds(d) => (d.attributes(), d.name().to_owned()),
            Obj::Gr(g) => (g.attributes().map_err(h5err)?, g.name().to_owned()),
        };
        let class_name = text_attr(&attrs, "MATLAB_class").unwrap_or_else(|| match obj {
            Obj::Gr(_) => "struct".into(),
            Obj::Ds(_) => String::new(),
        });
        let class = if class_name.is_empty() {
            Class::Unknown(0)
        } else {
            class_of(&class_name)
        };
        let mut info = Info {
            name: name.rsplit('/').next().unwrap_or_default().to_owned(),
            class,
            class_name: if class_name.is_empty() {
                "unknown".into()
            } else {
                class_name.clone()
            },
            dims: vec![1, 1],
            complex: false,
            sparse: false,
            global: u64_attr(&attrs, "MATLAB_global") == Some(1),
            nzmax: 0,
            nnz: None,
            fields: vec![],
            children: None,
            support: Support::Full,
        };
        let mut struct_array = false;
        match obj {
            Obj::Ds(ds) => {
                if u64_attr(&attrs, "MATLAB_empty") == Some(1) {
                    // An empty array stores its dimensions as the data.
                    let dims = ds
                        .read_slice::<u64>(&SliceInfo::all(ds.ndim()))
                        .map_err(h5err)?;
                    info.dims = dims.iter().copied().collect();
                    if info.dims.len() < 2 {
                        info.dims = vec![0, 0];
                    }
                } else {
                    info.dims = mat_dims(ds.shape());
                }
                info.complex = is_complex(ds);
                if class == Class::Cell && !is_reference(ds) {
                    return corrupt("A v7.3 cell array does not hold object references.");
                }
            }
            Obj::Gr(g) => {
                if let Some(rows) = u64_attr(&attrs, "MATLAB_sparse") {
                    let jc = g.dataset("jc").map_err(h5err)?;
                    let cols = jc.shape().first().copied().unwrap_or(1).saturating_sub(1);
                    info.sparse = true;
                    info.dims = vec![rows, cols];
                    info.nzmax = g
                        .dataset("data")
                        .map(|d| d.shape().iter().product::<u64>())
                        .unwrap_or(0);
                    if let Ok(d) = g.dataset("data") {
                        info.complex = is_complex(&d);
                    }
                } else if class == Class::Struct {
                    let (_, datasets) = g.members().map_err(h5err)?;
                    if let Some(d) = datasets.iter().find(|d| {
                        is_reference(d)
                            && !d.attributes().iter().any(|a| a.name == "MATLAB_class")
                    }) {
                        struct_array = true;
                        info.dims = mat_dims(d.shape());
                    }
                }
            }
        }
        info.support = match class {
            Class::Opaque => Support::MetadataOnly {
                code: "unsupported_object",
                reason: "MATLAB class instances (string, table, datetime and similar) are shown as metadata only.".into(),
            },
            Class::FunctionHandle => Support::MetadataOnly {
                code: "unsupported_function_handle",
                reason: "Function handles are shown as metadata only.".into(),
            },
            Class::Unknown(_) => Support::MetadataOnly {
                code: "unsupported_class",
                reason: "This HDF5 object carries no MATLAB class; values are not decoded.".into(),
            },
            _ => Support::Full,
        };
        Ok(Meta { info, struct_array })
    }

    fn fields(&self, g: &Group) -> Result<Vec<String>> {
        let (groups, datasets) = g.member_names().map_err(h5err)?;
        let mut members: Vec<String> = groups.into_iter().chain(datasets).collect();
        bound(
            "struct fields",
            members.len() as u128,
            self.lim.fields as u128,
        )?;
        // MATLAB records field order in MATLAB_fields: a variable-length list of one-byte characters
        // whose elements are global-heap references of 4 + offset-size + 4 bytes.
        let attrs = g.attributes().map_err(h5err)?;
        if let Some(a) = attrs.iter().find(|a| a.name == "MATLAB_fields")
            && matches!(a.datatype, Datatype::VarLen { .. })
        {
            let width = 8 + g.offset_size() as usize;
            let mut named = Vec::with_capacity(members.len());
            for r in a.raw_data.chunks_exact(width) {
                let bytes = g.resolve_vlen_reference_bytes(r, 1).map_err(h5err)?;
                bound(
                    "field name bytes",
                    bytes.len() as u128,
                    self.lim.name_bytes as u128,
                )?;
                named.push(
                    String::from_utf8_lossy(&bytes)
                        .trim_end_matches('\0')
                        .to_owned(),
                );
            }
            // Trusted only when it names exactly the stored members; otherwise fall back to link order.
            let mut a_sorted = named.clone();
            let mut m_sorted = members.clone();
            a_sorted.sort();
            m_sorted.sort();
            if a_sorted == m_sorted {
                return Ok(named);
            }
        }
        members.sort();
        Ok(members)
    }

    fn deref(&self, addr: u64) -> Result<Obj> {
        let refs = self.refs.get_or_init(|| {
            let index = || -> Result<HashMap<u64, Obj>> {
                let root = self.file.root_group().map_err(h5err)?;
                let refs = root.group("#refs#").map_err(h5err)?;
                let (groups, datasets) = refs.members().map_err(h5err)?;
                bound(
                    "referenced objects",
                    (groups.len() + datasets.len()) as u128,
                    MAX_REFS as u128,
                )?;
                Ok(groups
                    .into_iter()
                    .map(|g| (g.address(), Obj::Gr(g)))
                    .chain(datasets.into_iter().map(|d| (d.address(), Obj::Ds(d))))
                    .collect())
            };
            index().map_err(|e| e.to_string())
        });
        match refs {
            Ok(map) => map.get(&addr).cloned().ok_or_else(|| {
                Error::Corrupt("A cell or struct element points outside the #refs# group.".into())
            }),
            Err(e) => Err(Error::Corrupt(e.clone())),
        }
    }

    /// The object reference at zero-based column-major index `k` of a reference dataset.
    fn reference_at(&self, ds: &Dataset, k: u64) -> Result<Obj> {
        let dims = mat_dims(ds.shape());
        let mut rest = k;
        let mut start = vec![0u64; dims.len()];
        for (i, d) in dims.iter().enumerate() {
            start[i] = rest % (*d).max(1) + 1;
            rest /= (*d).max(1);
        }
        let region = Region {
            start,
            count: vec![1; dims.len()],
        };
        let r = ds
            .read_slice::<Ref>(&selection(ds.shape(), &region)?)
            .map_err(h5err)?;
        let addr = r
            .iter()
            .next()
            .ok_or_else(|| Error::Corrupt("An object reference is missing.".into()))?
            .0;
        self.deref(addr)
    }

    fn resolve(&self, node: &Node) -> Result<(Obj, Meta)> {
        if node.generation != self.generation || node.variable >= self.vars.len() {
            return Err(Error::Stale);
        }
        bound(
            "path depth",
            node.path.len() as u128,
            self.lim.depth as u128,
        )?;
        let mut obj = self.root(node.variable)?;
        let mut meta = self.meta(&obj)?;
        for step in &node.path {
            obj = match (step, &obj, meta.info.class) {
                (Step::Cell(i), Obj::Ds(ds), Class::Cell) => {
                    let n = numel(&meta.info.dims)?;
                    if *i == 0 || *i > n {
                        return Err(Error::BadRequest(
                            "The cell index is outside the cell array.".into(),
                        ));
                    }
                    self.reference_at(ds, i - 1)?
                }
                (Step::Field { element, field }, Obj::Gr(g), Class::Struct) => {
                    let names = self.fields(g)?;
                    let ne = numel(&meta.info.dims)?;
                    let name = names.get(*field as usize);
                    if *element == 0 || *element > ne || name.is_none() {
                        return Err(Error::BadRequest(
                            "The struct element or field is outside the struct.".into(),
                        ));
                    }
                    let name = name.unwrap();
                    if meta.struct_array {
                        let ds = g.dataset(name).map_err(h5err)?;
                        self.reference_at(&ds, element - 1)?
                    } else {
                        match g.group(name) {
                            Ok(child) => Obj::Gr(child),
                            Err(_) => Obj::Ds(g.dataset(name).map_err(h5err)?),
                        }
                    }
                }
                _ => {
                    return Err(Error::BadRequest(
                        "The path does not match the variable's class.".into(),
                    ));
                }
            };
            meta = self.meta(&obj)?;
        }
        Ok((obj, meta))
    }

    fn full_info(&self, obj: &Obj, meta: &Meta) -> Result<Info> {
        let mut info = meta.info.clone();
        match (obj, info.class) {
            (_, Class::Cell) => {
                let n = numel(&info.dims)?;
                bound("cell elements", n.into(), self.lim.cell_elements.into())?;
                info.children = Some(n);
            }
            (Obj::Gr(g), Class::Struct) if !info.sparse => {
                info.fields = self.fields(g)?;
                info.children = Some(numel(&info.dims)?.saturating_mul(info.fields.len() as u64));
            }
            (Obj::Gr(g), _) if info.sparse => {
                info.nnz = Some(self.jc(g, info.dims[1], info.dims[1])?.0)
            }
            _ => {}
        }
        Ok(info)
    }

    pub fn describe(&self, node: &Node) -> Result<Info> {
        let (obj, meta) = self.resolve(node)?;
        self.full_info(&obj, &meta)
    }

    pub fn read_slice(&self, node: &Node, region: &Region) -> Result<Slice> {
        let (obj, meta) = self.resolve(node)?;
        Ok(Slice {
            dims: meta.info.dims.clone(),
            region: region.clone(),
            data: self.slice(&obj, &meta, region)?,
        })
    }

    fn slice(&self, obj: &Obj, meta: &Meta, r: &Region) -> Result<Data> {
        let info = &meta.info;
        if let Support::MetadataOnly { code, reason } = &info.support {
            return Err(Error::Unsupported {
                code: *code,
                detail: reason.clone(),
            });
        }
        let cells = check_region(&info.dims, r, self.lim.page_cells)?;
        let empty = cells == 0 || info.dims.contains(&0);
        match (obj, info.class) {
            (_, Class::Cell | Class::Struct) if !info.sparse => Err(Error::BadRequest(
                "Cells and structs are read with children().".into(),
            )),
            (_, Class::Char) if empty => Ok(Data::Char {
                rows: vec![],
                lossy: false,
            }),
            (Obj::Ds(ds), Class::Char) => {
                if r.count[2..].iter().any(|c| *c != 1) {
                    return Err(Error::BadRequest(
                        "Text is read one two-dimensional slice at a time.".into(),
                    ));
                }
                let units: Vec<u16> = ds
                    .read_slice::<u16>(&selection(ds.shape(), r)?)
                    .map_err(h5err)?
                    .iter()
                    .copied()
                    .collect();
                let (rows, cols) = (r.count[0] as usize, r.count[1] as usize);
                if units.len() != rows * cols {
                    return corrupt("The text length does not match the array dimensions.");
                }
                let mut lossy = false;
                let out = (0..rows)
                    .map(|i| {
                        let row: Vec<u16> = (0..cols).map(|j| units[i + j * rows]).collect();
                        String::from_utf16(&row).unwrap_or_else(|_| {
                            lossy = true;
                            String::from_utf16_lossy(&row)
                        })
                    })
                    .collect();
                Ok(Data::Char { rows: out, lossy })
            }
            _ if empty => Ok(Data::Numeric {
                class: info.class,
                re: vec![],
                im: info.complex.then(Vec::new),
            }),
            (Obj::Gr(g), _) if info.sparse => {
                // Dense window of a sparse matrix: implicit entries are zero.
                let sp = self.sparse(g, info, r, 0, cells)?;
                let zero = if info.class == Class::Logical {
                    Scalar::Bool(false)
                } else {
                    Scalar::F64(0.0)
                };
                let mut re = vec![zero; cells as usize];
                let mut im = info.complex.then(|| vec![zero; cells as usize]);
                for e in &sp.entries {
                    let at = ((e.col - r.start[1]) * r.count[0] + (e.row - r.start[0])) as usize;
                    re[at] = e.re;
                    if let (Some(im), Some(v)) = (im.as_mut(), e.im) {
                        im[at] = v;
                    }
                }
                Ok(Data::Numeric {
                    class: info.class,
                    re,
                    im,
                })
            }
            (Obj::Ds(ds), class) => {
                let (re, im) = read_numeric(ds, &selection(ds.shape(), r)?, class, info.complex)?;
                if re.len() as u64 != cells {
                    return corrupt("A data element length does not match the array dimensions.");
                }
                Ok(Data::Numeric { class, re, im })
            }
            _ => corrupt("The variable's storage does not match its class."),
        }
    }

    /// `jc[c0..=c1]` of a sparse group, plus the total nonzero count `jc[cols]`.
    fn jc(&self, g: &Group, c0: u64, c1: u64) -> Result<(u64, Vec<u64>)> {
        let jc = g.dataset("jc").map_err(h5err)?;
        let len = jc.shape().first().copied().unwrap_or(0);
        if len == 0 || c1 >= len {
            return corrupt("The sparse column index is shorter than the matrix.");
        }
        let read = |a: u64, b: u64| -> Result<Vec<u64>> {
            let sel = SliceInfo {
                selections: vec![SliceInfoElem::Slice {
                    start: a,
                    end: b + 1,
                    step: 1,
                }],
            };
            Ok(jc
                .read_slice::<u64>(&sel)
                .map_err(h5err)?
                .iter()
                .copied()
                .collect())
        };
        let total = *read(len - 1, len - 1)?.first().unwrap_or(&0);
        Ok((total, read(c0, c1)?))
    }

    fn sparse(
        &self,
        g: &Group,
        info: &Info,
        r: &Region,
        skip: u64,
        limit: u64,
    ) -> Result<SparseSlice> {
        if r.start.len() != 2 || r.count.len() != 2 {
            return Err(Error::BadRequest(
                "A sparse region is two-dimensional.".into(),
            ));
        }
        check_region(&info.dims, r, u64::MAX)?;
        let (c0, cc) = (r.start[1] - 1, r.count[1]);
        let (nnz, cols) = self.jc(g, c0, c0 + cc)?;
        let (first, last) = (cols[0], *cols.last().unwrap_or(&cols[0]));
        if cols.windows(2).any(|w| w[0] > w[1]) || last > nnz {
            return corrupt("The sparse column index is not ascending.");
        }
        bound(
            "sparse entries read",
            (last - first).into(),
            self.lim.cell_elements.into(),
        )?;
        let span = |name: &str| -> Result<Option<Dataset>> {
            match g.dataset(name) {
                Ok(d) => Ok(Some(d)),
                Err(_) if nnz == 0 => Ok(None),
                Err(e) => Err(h5err(e)),
            }
        };
        let sel = SliceInfo {
            selections: vec![SliceInfoElem::Slice {
                start: first,
                end: last,
                step: 1,
            }],
        };
        let ir: Vec<u64> = match span("ir")? {
            Some(d) if last > first => d
                .read_slice::<u64>(&sel)
                .map_err(h5err)?
                .iter()
                .copied()
                .collect(),
            _ => vec![],
        };
        let (re, im) = match span("data")? {
            Some(d) if last > first => {
                let class = if info.class == Class::Logical {
                    Class::Logical
                } else {
                    info.class
                };
                read_numeric(&d, &sel, class, info.complex)?
            }
            _ => (vec![], None),
        };
        if ir.len() != re.len() {
            return corrupt("The sparse row index and values differ in length.");
        }
        let (r0, r1) = (r.start[0] - 1, r.start[0] - 1 + r.count[0]);
        let mut entries = vec![];
        let (mut skipped, mut seen, mut has_more) = (0u64, 0u64, false);
        for (j, w) in cols.windows(2).enumerate() {
            for k in (w[0] - first)..(w[1] - first) {
                let row = ir[k as usize];
                if row < r0 || row >= r1 {
                    continue;
                }
                if seen < skip {
                    seen += 1;
                    skipped += 1;
                    continue;
                }
                if entries.len() as u64 >= limit {
                    has_more = true;
                    break;
                }
                entries.push(SparseEntry {
                    row: row + 1,
                    col: c0 + j as u64 + 1,
                    re: re[k as usize],
                    im: im.as_ref().map(|v| v[k as usize]),
                });
            }
        }
        Ok(SparseSlice {
            class: info.class,
            shape: [info.dims[0], info.dims[1]],
            nnz,
            skipped,
            entries,
            has_more,
        })
    }

    pub fn read_sparse(
        &self,
        node: &Node,
        region: &Region,
        skip: u64,
        limit: u64,
    ) -> Result<SparseSlice> {
        let (obj, meta) = self.resolve(node)?;
        match obj {
            Obj::Gr(g) if meta.info.sparse => {
                self.sparse(&g, &meta.info, region, skip, limit.min(self.lim.page_cells))
            }
            _ => Err(Error::BadRequest("The variable is not sparse.".into())),
        }
    }

    pub fn children(&self, node: &Node, offset: u64, limit: u64) -> Result<ChildPage> {
        let (obj, meta) = self.resolve(node)?;
        let info = self.full_info(&obj, &meta)?;
        let (names, per) = match (&obj, info.class) {
            (Obj::Ds(_), Class::Cell) => (vec![], 1u64),
            (Obj::Gr(_), Class::Struct) if !info.sparse => {
                let per = info.fields.len() as u64;
                (info.fields.clone(), per)
            }
            _ => {
                return Err(Error::BadRequest(
                    "Only cells and structs have children.".into(),
                ));
            }
        };
        let total = info.children.unwrap_or(0);
        let end = offset
            .saturating_add(limit.min(self.lim.children_page))
            .min(total);
        if offset < end {
            bound(
                "path depth",
                node.path.len() as u128 + 1,
                self.lim.depth as u128,
            )?;
        }
        let mut items = vec![];
        for k in offset..end {
            let (step, label) = if names.is_empty() {
                (
                    Step::Cell(k + 1),
                    format!("{{{}}}", subscripts(k, &info.dims)),
                )
            } else {
                let (el, f) = (k / per, (k % per) as usize);
                let label = if info.dims.iter().all(|d| *d == 1) {
                    format!(".{}", names[f])
                } else {
                    format!("({}).{}", subscripts(el, &info.dims), names[f])
                };
                (
                    Step::Field {
                        element: el + 1,
                        field: f as u32,
                    },
                    label,
                )
            };
            let mut path = node.path.clone();
            path.push(step);
            let child = Node {
                generation: self.generation,
                variable: node.variable,
                path,
            };
            let (cobj, cmeta) = self.resolve(&child)?;
            items.push(Child {
                preview: self.preview(&cobj, &cmeta),
                info: cmeta.info,
                node: child,
                label,
            });
        }
        Ok(ChildPage {
            total,
            offset,
            items,
        })
    }

    fn preview(&self, obj: &Obj, meta: &Meta) -> Option<Data> {
        let info = &meta.info;
        let small = |cap: u64| numel(&info.dims).is_ok_and(|n| n <= cap);
        let ok = match info.class {
            Class::Char => info.dims.len() == 2 && small(256),
            Class::Cell | Class::Struct => false,
            _ => !info.sparse && small(16) && matches!(info.support, Support::Full),
        };
        if !ok {
            return None;
        }
        self.slice(obj, meta, &Region::first_page(&info.dims, 256))
            .ok()
    }
}

fn numel(dims: &[u64]) -> Result<u64> {
    dims.iter()
        .try_fold(1u64, |a, d| a.checked_mul(*d))
        .ok_or(Error::TooLarge {
            what: "element count",
            got: u128::MAX,
            limit: u64::MAX.into(),
        })
}
