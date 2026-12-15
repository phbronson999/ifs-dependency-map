use crate::analyze;
use crate::datatypes;
use crate::db;
use crate::deployini::{self, DeployIni};
use crate::entity;
use crate::marble::{self, ParsedMarble, RefKind};
use crate::model::*;
use crate::plsql::{self, ParsedPlsql};
use crate::scan;
use crate::upgrade;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Default)]
pub struct IndexOptions<'a> {
    pub core: Option<&'a Path>,
    pub cust: Option<&'a Path>,
    /// The previous Core (an older checkout, or the Impact Analyzer's `Base` folder), for
    /// the upgrade comparison. Only read where a Cust customization needs it.
    pub prev_core: Option<&'a Path>,
    /// Set from another thread to stop indexing early (`try_index` then returns `Cancelled`).
    pub cancel: Option<&'a AtomicBool>,
    /// Told what indexing is doing: a stage ("Reading Core files"), and while files are read,
    /// how many of how many (0, 0 otherwise). Called at most every few hundred files.
    pub progress: Option<&'a (dyn Fn(&str, usize, usize) + Sync)>,
}

/// Indexing was stopped through `IndexOptions::cancel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

enum Parsed {
    Marble(ParsedMarble),
    Plsql(ParsedPlsql),
    Deploy(DeployIni),
    Db(db::ParsedDb),
    Entity(entity::ParsedEntity),
    /// An `.enumeration`, read by the entity parser: name, component, layer and values.
    Enumeration(entity::ParsedEntity),
    /// A `.utility`, read by the entity parser: name, component, layer and package name.
    Utility(entity::ParsedEntity),
}

impl crate::codec::Codec for Parsed {
    fn enc(&self, w: &mut Vec<u8>) {
        match self {
            Parsed::Marble(p) => {
                0usize.enc(w);
                p.enc(w);
            }
            Parsed::Plsql(p) => {
                1usize.enc(w);
                p.enc(w);
            }
            Parsed::Deploy(p) => {
                2usize.enc(w);
                p.enc(w);
            }
            Parsed::Db(p) => {
                3usize.enc(w);
                p.enc(w);
            }
            Parsed::Entity(p) => {
                4usize.enc(w);
                p.enc(w);
            }
            Parsed::Enumeration(p) => {
                5usize.enc(w);
                p.enc(w);
            }
            Parsed::Utility(p) => {
                6usize.enc(w);
                p.enc(w);
            }
        }
    }
    fn dec(r: &mut crate::codec::Reader) -> Result<Self, String> {
        use crate::codec::Codec;
        Ok(match usize::dec(r)? {
            0 => Parsed::Marble(Codec::dec(r)?),
            1 => Parsed::Plsql(Codec::dec(r)?),
            2 => Parsed::Deploy(Codec::dec(r)?),
            3 => Parsed::Db(Codec::dec(r)?),
            4 => Parsed::Entity(Codec::dec(r)?),
            5 => Parsed::Enumeration(Codec::dec(r)?),
            6 => Parsed::Utility(Codec::dec(r)?),
            n => return Err(format!("bad parsed kind {n} in cache")),
        })
    }
}

/// One root's files as scanned, each with its parse result (the parsed file and its line
/// count, or a note saying why it couldn't be read). Core doesn't change between edits of
/// Cust code, so `ifsdep-ai` keeps Core's in a cache and re-indexes from it.
pub struct RootFiles {
    root: String,
    files: Vec<scan::Scanned>,
    results: Vec<Result<(Parsed, usize), String>>,
    notes: Vec<String>,
}

/// Files per independently decoded chunk of a cache.
const CACHE_CHUNK: usize = 1024;

/// Identifies the build that wrote a cache: a cache is only read back by the same build.
const CACHE_MAGIC: &str = concat!("ifsdep core cache ", env!("CARGO_PKG_VERSION"), " 5");

impl RootFiles {
    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn encode(&self) -> Vec<u8> {
        use crate::codec::Codec;
        let mut w = Vec::new();
        CACHE_MAGIC.to_string().enc(&mut w);
        self.root.enc(&mut w);
        self.notes.enc(&mut w);
        self.files.enc(&mut w);
        // In chunks, each with its length, so `decode` can read them on every core.
        let chunks: Vec<&[Result<(Parsed, usize), String>]> = self.results.chunks(CACHE_CHUNK).collect();
        chunks.len().enc(&mut w);
        for c in chunks {
            let mut b = Vec::new();
            c.len().enc(&mut b);
            for r in c {
                r.enc(&mut b);
            }
            b.len().enc(&mut w);
            w.extend_from_slice(&b);
        }
        w
    }

    /// Reads a cache written by `encode`. Fails for a cache from another build or another root.
    pub fn decode(bytes: &[u8], root: &Path) -> Result<RootFiles, String> {
        use crate::codec::{Codec, Reader};
        let mut r = Reader::new(bytes);
        let magic = String::dec(&mut r).unwrap_or_default();
        if magic != CACHE_MAGIC {
            return Err("the Core cache was written by another version".into());
        }
        let cached_root = String::dec(&mut r)?;
        if cached_root != root.display().to_string() {
            return Err(format!("the Core cache is for {cached_root}"));
        }
        let notes = Codec::dec(&mut r)?;
        let files: Vec<scan::Scanned> = Codec::dec(&mut r)?;
        let n: usize = Codec::dec(&mut r)?;
        let mut chunks = Vec::with_capacity(n.min(bytes.len()));
        for _ in 0..n {
            let len: usize = Codec::dec(&mut r)?;
            chunks.push(r.take_bytes(len)?);
        }
        let decoded = crate::par::map(&chunks, &|| true, &|_, c| -> Result<Vec<ReadResult>, String> {
            let mut cr = Reader::new(c);
            let v = Codec::dec(&mut cr)?;
            if cr.at_end() { Ok(v) } else { Err("the Core cache is damaged".into()) }
        });
        let mut results = Vec::with_capacity(files.len());
        for d in decoded {
            results.extend(d.ok_or("the Core cache is damaged")??);
        }
        if files.len() != results.len() || !r.at_end() {
            return Err("the Core cache is damaged".into());
        }
        Ok(RootFiles { root: cached_root, files, results, notes })
    }
}

/// Scans and parses one root (on every core).
pub fn read_root(
    root: &Path,
    cancel: Option<&AtomicBool>,
    progress: Option<&(dyn Fn(&str, usize, usize) + Sync)>,
    layer: Layer,
) -> Result<RootFiles, Cancelled> {
    let go = || !cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    let report = |stage: &str, done: usize, total: usize| {
        if let Some(p) = progress {
            p(stage, done, total);
        }
    };
    report(&format!("Finding {layer:?} files"), 0, 0);
    let (files, notes) = scan::scan_root(root);
    let (total, stage) = (files.len(), format!("Reading {layer:?} files"));
    // Reading and parsing is most of the time on a full Core, and each file is independent:
    // parse on every core; results stay in scan order so the index is the same.
    let results = parse_all(&files, &go, &|n| {
        if n % 250 == 0 || n == total {
            report(&stage, n, total);
        }
    });
    if !go() {
        return Err(Cancelled);
    }
    Ok(RootFiles { root: root.display().to_string(), files, results, notes })
}

const ENTITY_LIKE: &[&str] = &["entity", "query", "virtual", "structure", "summary", "singleton"];

/// Template methods that IFS generates from the .entity / .projection model, so an
/// `@Override` of them has a base even when no file declares one. Taken from the names
/// Core overrides with no declared base in hundreds of packages (25R1).
const GENERATED_METHODS: &[&str] = &[
    "Check_Insert___", "Insert___", "Check_Common___", "Prepare_Insert___", "Check_Update___",
    "Update___", "Check_Delete___", "Delete___", "Check_Exist___", "Unpack___", "New__", "Modify__",
    "Remove__", "Exist", "Get", "Raise_Record_Not_Exist___", "Raise_Record_Exist___",
    "Raise_Record_Access_Blocked___", "Raise_Constraint_Violated___", "Finite_State_Set___",
    "Finite_State_Machine___", "Finite_State_Add_To_Attr___", "CRUD_Create___", "CRUD_Update___",
    "CRUD_Delete___", "CRUD_Default___", "CRUD_Default_Copy___", "CRUD_Upload___",
];

/// Groups declarations that would clash if defined twice.
pub fn kind_group(kind: &str) -> &str {
    if ENTITY_LIKE.contains(&kind) {
        "entity"
    } else if kind == "procedure" || kind == "function" {
        // PL/SQL and projection functions share the word; PL/SQL objects have no section,
        // so the caller combines this with the section to tell them apart.
        "method"
    } else {
        kind
    }
}

fn strip_cust(stem: &str) -> &str {
    stem.strip_suffix("-Cust").or_else(|| stem.strip_suffix("-cust")).unwrap_or(stem)
}

/// Reads and parses `files` on all cores. Each result is the parsed file and its line count,
/// or a note saying why it couldn't be read. `go` is asked between files (false stops early:
/// the caller checks for cancellation); `done` gets the number of files finished so far.
/// One file's parse result and its line count, or why it couldn't be read.
type ReadResult = Result<(Parsed, usize), String>;

fn parse_all(files: &[scan::Scanned], go: &(dyn Fn() -> bool + Sync), done: &(dyn Fn(usize) + Sync)) -> Vec<Result<(Parsed, usize), String>> {
    use std::sync::atomic::AtomicUsize;
    let parse_one = |s: &scan::Scanned| -> Result<(Parsed, usize), String> {
        let text = match std::fs::read(&s.abs) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => return Err(format!("could not read {}: {e}", s.abs.display())),
        };
        let p = match s.kind {
            FileKind::Client | FileKind::Projection | FileKind::Fragment => Parsed::Marble(marble::parse(&text, s.kind)),
            FileKind::Plsvc | FileKind::Plsql => Parsed::Plsql(plsql::parse(&text)),
            FileKind::DeployIni => Parsed::Deploy(deployini::parse(&text)),
            FileKind::Views | FileKind::Storage | FileKind::Cre => Parsed::Db(db::parse(&text)),
            FileKind::Entity => Parsed::Entity(entity::parse(&text)),
            FileKind::Enumeration => Parsed::Enumeration(entity::parse(&text)),
            FileKind::Utility => Parsed::Utility(entity::parse(&text)),
        };
        Ok((p, text.lines().count()))
    };
    let finished = AtomicUsize::new(0);
    let out = crate::par::map(files, go, &|_, s| {
        let r = parse_one(s);
        done(finished.fetch_add(1, Ordering::Relaxed) + 1);
        r
    });
    out.into_iter().map(|r| r.unwrap_or_else(|| Err(String::new()))).collect()
}

/// Indexes the folders. With a `cancel` flag set midway, returns an empty index with a note;
/// use `try_index` to tell cancellation apart.
pub fn index(opts: &IndexOptions) -> Index {
    try_index(opts).unwrap_or_else(|Cancelled| Index { notes: vec!["Indexing was cancelled.".into()], ..Default::default() })
}

pub fn try_index(opts: &IndexOptions) -> Result<Index, Cancelled> {
    try_index_with(opts, None)
}

/// As `try_index`, with Core's files already read (`core`, from `read_root` or a cache)
/// instead of scanning `opts.core`.
pub fn try_index_with(opts: &IndexOptions, core: Option<RootFiles>) -> Result<Index, Cancelled> {
    // Checked between files and between stages: stopping takes at most one stage.
    let check = || if opts.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) { Err(Cancelled) } else { Ok(()) };
    let report = |stage: &str, done: usize, total: usize| {
        if let Some(p) = opts.progress {
            p(stage, done, total);
        }
    };
    let start = Instant::now();
    let mut idx = Index {
        version: 1,
        core_root: opts.core.map(|p| p.display().to_string()),
        cust_root: opts.cust.map(|p| p.display().to_string()),
        ..Default::default()
    };
    let mut parsed: Vec<Parsed> = Vec::new();

    // 1. Scan and parse both roots.
    let mut core = core;
    for (root, layer) in [(opts.core, Layer::Core), (opts.cust, Layer::Cust)] {
        let Some(root) = root else { continue };
        let given = if layer == Layer::Core { core.take() } else { None };
        if given.is_none() && !root.is_dir() {
            idx.notes.push(format!("{layer:?} folder not found: {}", root.display()));
            continue;
        }
        let RootFiles { files, results: read, notes, .. } = match given {
            Some(g) => g,
            None => read_root(root, opts.cancel, opts.progress, layer)?,
        };
        idx.notes.extend(notes);
        idx.stamps.extend(files.iter().map(|s| crate::stamp::Stamp { path: s.abs.display().to_string(), size: s.size, modified: s.modified }));
        check()?;
        for (s, r) in files.into_iter().zip(read) {
            let (p, lines) = match r {
                Ok(r) => r,
                Err(note) => {
                    idx.notes.push(note);
                    continue;
                }
            };
            let (hdr_component, hdr_layer) = match &p {
                Parsed::Marble(m) => (m.component.clone(), m.layer.clone()),
                Parsed::Plsql(p) => (p.component.clone(), p.layer.clone()),
                Parsed::Deploy(d) => (d.component.clone(), None),
                Parsed::Db(d) => (None, d.layer.clone()),
                Parsed::Entity(e) | Parsed::Enumeration(e) | Parsed::Utility(e) => (e.component.clone(), e.layer.clone()),
            };
            let component = hdr_component
                .or_else(|| s.path_component.clone())
                .unwrap_or_else(|| "UNKNOWN".into());
            *idx.stats.by_kind.entry(format!("{:?}", s.kind).to_lowercase()).or_default() += 1;
            idx.files.push(SourceFile {
                id: idx.files.len(),
                rel_path: s.rel,
                abs_path: s.abs.display().to_string(),
                root: layer,
                kind: s.kind,
                component,
                declared_layer: hdr_layer,
                unit: None,
                role: FileRole::Config,
                lines,
            });
            parsed.push(p);
        }
    }

    check()?;
    report("Grouping files", 0, 0);
    // Packages renamed by their model's DB_PACKAGE_NAME, by LU (upper); a Cust rename wins.
    let mut renamed: HashMap<String, String> = HashMap::new();
    for root in [Layer::Core, Layer::Cust] {
        for (fi, p) in parsed.iter().enumerate() {
            let (Parsed::Entity(e) | Parsed::Utility(e)) = p else { continue };
            if let (Some((lu, _)), Some(pkg), true) = (&e.name, &e.package, idx.files[fi].root == root) {
                renamed.insert(lu.to_ascii_uppercase(), pkg.clone());
            }
        }
    }
    let lu_package = |lu: &str| plsql::lu_package(lu, renamed.get(&lu.to_ascii_uppercase()).map(String::as_str));
    // 2. Group files into logical units.
    let mut unit_map: HashMap<(UnitKind, String), usize> = HashMap::new();
    for fi in 0..idx.files.len() {
        let f = &idx.files[fi];
        let stem = Path::new(&f.rel_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let base_stem = strip_cust(&stem).to_string();
        let (kind, name) = match (&parsed[fi], f.kind) {
            (Parsed::Marble(m), FileKind::Client) => (UnitKind::Client, m.name.clone().unwrap_or(base_stem)),
            (Parsed::Marble(m), FileKind::Projection) => {
                (UnitKind::Projection, m.name.clone().unwrap_or(base_stem))
            }
            (Parsed::Marble(m), FileKind::Fragment) => (UnitKind::Fragment, m.name.clone().unwrap_or(base_stem)),
            (Parsed::Plsql(_), FileKind::Plsvc) => (UnitKind::Plsvc, base_stem),
            (Parsed::Plsql(_), FileKind::Plsql) => (UnitKind::Package, lu_package(&base_stem)),
            _ => continue,
        };
        let component = f.component.clone();
        let root = f.root;
        let ui = *unit_map.entry((kind, name.to_ascii_uppercase())).or_insert_with(|| {
            idx.units.push(Unit {
                id: format!("u{}", idx.units.len()),
                kind,
                name: name.clone(),
                component: component.clone(),
                origin: root,
                files: Vec::new(),
                has_overlay: false,
            });
            idx.units.len() - 1
        });
        idx.units[ui].files.push(fi);
    }
    for u in &mut idx.units {
        let core_file = u.files.iter().copied().find(|&f| idx.files[f].root == Layer::Core);
        u.origin = if core_file.is_some() { Layer::Core } else { Layer::Cust };
        if let Some(cf) = core_file {
            u.component = idx.files[cf].component.clone();
        }
        for &f in &u.files {
            let file = &mut idx.files[f];
            file.unit = Some(u.id.clone());
            file.role = if u.origin == Layer::Core && file.root == Layer::Cust {
                u.has_overlay = true;
                FileRole::Overlay
            } else {
                FileRole::Base
            };
        }
    }
    let file_unit = |idx: &Index, fi: usize| -> Option<usize> { idx.files[fi].unit.as_deref().map(id_index) };

    check()?;
    report("Collecting declarations", 0, 0);
    // 3. Objects.
    let mut pending_refs: Vec<(usize, marble::Ref)> = Vec::new();
    let mut method_objects: HashMap<(usize, usize), usize> = HashMap::new();
    // Actions and functions whose modifier comes from the `@Override entity` they're bound in.
    let mut inherited_modifier: HashSet<usize> = HashSet::new();
    for fi in 0..idx.files.len() {
        let Some(ui) = file_unit(&idx, fi) else { continue };
        let unit_id = idx.units[ui].id.clone();
        match &parsed[fi] {
            Parsed::Marble(m) => {
                for d in &m.decls {
                    let oi = idx.objects.len();
                    if d.inherited {
                        inherited_modifier.insert(oi);
                    }
                    idx.objects.push(Object {
                        id: format!("o{oi}"),
                        unit: unit_id.clone(),
                        file: fi,
                        kind: d.kind.clone(),
                        name: d.name.clone(),
                        line: d.line,
                        modifier: d.modifier.clone(),
                        section: Some(d.section),
                        target: d.target.clone(),
                        dynamic: d.dynamic.clone(),
                        base: None,
                        base_origin: None,
                        base_generated: false,
                        generated: false,
                    });
                    for r in &d.refs {
                        pending_refs.push((oi, r.clone()));
                    }
                }
            }
            Parsed::Plsql(p) => {
                for (mi, m) in p.methods.iter().enumerate() {
                    let oi = idx.objects.len();
                    method_objects.insert((fi, mi), oi);
                    idx.objects.push(Object {
                        id: format!("o{oi}"),
                        unit: unit_id.clone(),
                        file: fi,
                        kind: m.kind.to_string(),
                        name: m.name.clone(),
                        line: m.line,
                        modifier: m.modifier.clone(),
                        section: None,
                        target: None,
                        dynamic: m.dynamic.clone(),
                        base: None,
                        base_origin: None,
                        base_generated: false,
                        generated: false,
                    });
                }
            }
            Parsed::Deploy(_) | Parsed::Db(_) | Parsed::Entity(_) | Parsed::Enumeration(_) | Parsed::Utility(_) => {}
        }
    }

    // Generated methods: from each LU's .entity, IFS generates into its Xxx_API package
    // `Get()` (the whole Public_Rec), `Get_<Attr>()` per public attribute and `Get_<Attr>_Db()`
    // per public enumeration, except for attributes with EXCLUDE_GET_METHOD. They are in no
    // source file, so they become objects pointing at the entity; a name the package declares
    // itself is the hand-written method instead. Derived attributes they return are linked to
    // what their DB_SQL_IMPLEMENTATION calls further down. Each state machine event generates a
    // `<Event>__` procedure (`PromoteToAppInProgress` → `Promote_To_App_In_Progress__`, and
    // `Commit Work Package` → `Commit_Work_Package__`).
    let mut generated_reads: Vec<(usize, usize, usize)> = Vec::new(); // (object, entity file, attribute)
    // Entity packages and what decides the members IFS generates into them beyond the
    // template: the states of their state machine, whether the entity is a lookup, and
    // whether a key attribute is an enumeration.
    let mut entity_packages: HashMap<usize, (Vec<String>, bool, bool)> = HashMap::new();
    {
        let mut by_lu: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for fi in 0..idx.files.len() {
            if let Parsed::Entity(entity::ParsedEntity { name: Some((lu, _)), .. }) = &parsed[fi] {
                by_lu.entry(lu.to_ascii_uppercase()).or_default().push(fi);
            }
        }
        // What each package declares itself, collected once (one pass over every object per LU
        // took most of this stage on a full Core).
        let mut declared_in: HashMap<String, HashSet<String>> = HashMap::new();
        // An @Override/@Overtake layers over the generated method, so it doesn't replace it.
        for o in idx.objects.iter().filter(|o| o.modifier.is_none()) {
            declared_in.entry(o.unit.clone()).or_default().insert(o.name.to_ascii_uppercase());
        }
        let none = HashSet::new();
        for files in by_lu.values_mut() {
            // Core first: its attributes come before the Cust ones.
            files.sort_by_key(|&f| idx.files[f].root != Layer::Core);
        }
        // An entity BASED_ON another gets that entity's generated methods too (25R1: JtTask is
        // based on WorkTask, and Core calls Jt_Task_API.Get_Site and the like ~500 times).
        let based_on: HashMap<&str, Vec<usize>> = by_lu
            .iter()
            .filter_map(|(lu, files)| {
                let Parsed::Entity(e) = &parsed[files[0]] else { return None };
                Some((lu.as_str(), by_lu.get(&e.based_on.as_ref()?.to_ascii_uppercase())?.clone()))
            })
            .collect();
        for (lu_key, own) in &by_lu {
            let mut files = own.clone();
            files.extend(based_on.get(lu_key.as_str()).into_iter().flatten().copied());
            let Parsed::Entity(base) = &parsed[files[0]] else { continue };
            let (lu, lu_line) = base.name.clone().expect("grouped by name");
            let Some(&pu) = unit_map.get(&(UnitKind::Package, lu_package(&lu).to_ascii_uppercase())) else { continue };
            let unit_id = idx.units[pu].id.clone();
            let (states, lookup, enum_key) = entity_packages.entry(pu).or_default();
            *lookup |= base.implementation.as_deref() == Some("lookup");
            for &f in files.iter() {
                if let Parsed::Entity(e) = &parsed[f] {
                    states.extend(e.states.iter().cloned());
                    *enum_key |= e.attributes.iter().any(|a| a.key && a.enumeration);
                }
            }
            let declared = declared_in.get(&unit_id).unwrap_or(&none);
            let mut made: HashSet<String> = HashSet::new();
            // A per-attribute getter exists next to a hand-written method of the same name: they
            // are overloads (the getter takes the LU's keys), e.g. Customer_Order_API's
            // Get_Customer_Po_No(order_no_) and Get_Customer_Po_No(customer_po_no_, customer_no_, ...).
            // Get() itself is replaced by a hand-written one.
            let mut add = |idx: &mut Index, kind: &str, name: String, file: usize, line: usize, overload: bool| -> Option<usize> {
                let upper = name.to_ascii_uppercase();
                if (!overload && declared.contains(&upper)) || !made.insert(upper) {
                    return None;
                }
                let oi = idx.objects.len();
                idx.objects.push(Object {
                    id: format!("o{oi}"),
                    unit: unit_id.clone(),
                    file,
                    kind: kind.into(),
                    name,
                    line,
                    modifier: None,
                    section: None,
                    target: None,
                    dynamic: None,
                    base: None,
                    base_origin: None,
                    base_generated: false,
                    generated: true,
                });
                Some(oi)
            };
            let get = add(&mut idx, "function", "Get".into(), files[0], lu_line, false);
            for &f in files.iter() {
                let Parsed::Entity(e) = &parsed[f] else { continue };
                for (event, line) in &e.events {
                    add(&mut idx, "procedure", format!("{}__", plsql::snake_name(&capitalized_words(event))), f, *line, false);
                }
                for (ai, a) in e.attributes.iter().enumerate() {
                    if a.name.is_empty() || !a.public || a.exclude_get {
                        continue;
                    }
                    let name = a.get_method.clone().unwrap_or_else(|| generated_name(format!("Get_{}", plsql::snake_name(&a.name)), ""));
                    let getter = add(&mut idx, "function", name, f, a.line, true);
                    // Also for a LOOKUP with an ENUMERATION_NAME (25R1: Core calls 46 of these
                    // and none is hand-written, e.g. Company_API.Get_Country_Db).
                    let lookup = a.datatype.as_deref() == Some("LOOKUP") && a.enumeration_name.is_some();
                    if a.enumeration || lookup {
                        let name = a.get_method_db.clone().unwrap_or_else(|| generated_name(format!("Get_{}", plsql::snake_name(&a.name)), "_Db"));
                        add(&mut idx, "function", name, f, a.line, true);
                    }
                    // LONG_TEXT and BINARY attributes are written with a generated Write_<Attr>__.
                    if matches!(a.datatype.as_deref(), Some("LONG_TEXT" | "BINARY")) {
                        add(&mut idx, "procedure", generated_name(format!("Write_{}", plsql::snake_name(&a.name)), "__"), f, a.line, true);
                    }
                    if a.implementation.is_some() {
                        for o in [get, getter].into_iter().flatten() {
                            generated_reads.push((o, f, ai));
                        }
                    }
                }
            }
        }
    }

    check()?;
    report("Linking files", 0, 0);
    // 4. Unit-level edges.
    let mut edges: Vec<Edge> = Vec::new();
    let mut unresolved: Vec<Finding> = Vec::new();
    let push_edge = |edges: &mut Vec<Edge>, e: Edge| {
        let mut e = e;
        e.id = edges.len();
        edges.push(e);
    };
    let edge = |from: String, to: String, kind: EdgeKind, file: usize, line: usize, layer: Layer| Edge {
        id: 0,
        from,
        to,
        kind,
        file,
        line,
        layer,
        dynamic: None,
        guards: Vec::new(),
        count: 1,
        detail: None,
    };

    // A client with no `projection X;` in any of its files uses the projection with its own name
    // (25R1: 651 of the 655 clients without the line have one, and call its functions).
    let declares_projection: HashSet<usize> = (0..idx.files.len())
        .filter(|&fi| matches!(&parsed[fi], Parsed::Marble(m) if m.projection.is_some()))
        .filter_map(|fi| file_unit(&idx, fi))
        .collect();
    for fi in 0..idx.files.len() {
        let Some(ui) = file_unit(&idx, fi) else { continue };
        let from = idx.units[ui].id.clone();
        let layer = idx.files[fi].root;
        // Core code only sees Core units; a pure Cust unit with the same name is not it.
        let lookup = |kind: UnitKind, name: String| -> Option<usize> {
            unit_map.get(&(kind, name)).copied().filter(|&t| layer == Layer::Cust || idx.units[t].origin == Layer::Core)
        };
        match &parsed[fi] {
            Parsed::Marble(m) => {
                if let Some((p, line)) = &m.projection {
                    match lookup(UnitKind::Projection, p.to_ascii_uppercase()) {
                        Some(t) => push_edge(
                            &mut edges,
                            edge(from.clone(), idx.units[t].id.clone(), EdgeKind::UsesProjection, fi, *line, layer),
                        ),
                        None => unresolved.push(unresolved_finding(&idx, fi, *line, "projection", p, &from)),
                    }
                } else if idx.files[fi].kind == FileKind::Client
                    && idx.files[fi].role == FileRole::Base
                    && !declares_projection.contains(&ui)
                {
                    if let Some(t) = lookup(UnitKind::Projection, idx.units[ui].name.to_ascii_uppercase()) {
                        let mut e = edge(from.clone(), idx.units[t].id.clone(), EdgeKind::UsesProjection, fi, m.header_line.max(1), layer);
                        e.detail = Some("same name".into());
                        push_edge(&mut edges, e);
                    }
                }
                for inc in &m.includes {
                    match lookup(UnitKind::Fragment, inc.name.to_ascii_uppercase()) {
                        Some(t) => {
                            let mut e =
                                edge(from.clone(), idx.units[t].id.clone(), EdgeKind::Include, fi, inc.line, layer);
                            e.dynamic = inc.dynamic.clone();
                            push_edge(&mut edges, e);
                        }
                        None => unresolved.push(unresolved_finding(&idx, fi, inc.line, "fragment", &inc.name, &from)),
                    }
                }
            }
            Parsed::Plsql(p) => {
                // Aggregate calls per (target package, effective guard). The edge keeps the guards
                // every one of its calls has.
                type Calls = (usize, usize, Vec<String>, Vec<String>);
                let mut agg: BTreeMap<(usize, Option<String>), Calls> = BTreeMap::new();
                for c in p.calls.iter().filter(|c| !c.package.is_empty()) {
                    let Some(t) = lookup(UnitKind::Package, c.package.clone()) else { continue };
                    if t == ui {
                        continue;
                    }
                    let mut all = c.guards.clone();
                    for d in c.in_method.iter().flat_map(|&m| &p.methods[m].dynamic_all) {
                        if !all.contains(d) {
                            all.push(d.clone());
                        }
                    }
                    // The target's own component when a guard names it, else as before: the
                    // nearest `$IF`'s first component, else the method's annotation.
                    let tgt = &idx.units[t].component;
                    let guard = if all.contains(tgt) {
                        Some(tgt.clone())
                    } else {
                        c.guard.clone().or_else(|| c.in_method.and_then(|m| p.methods[m].dynamic.clone()))
                    };
                    let entry = agg.entry((t, guard)).or_insert_with(|| (0, c.line, Vec::new(), all.clone()));
                    entry.3.retain(|g| all.contains(g));
                    entry.0 += 1;
                    if !entry.2.contains(&c.method) {
                        entry.2.push(c.method.clone());
                    }
                }
                for ((t, guard), (count, line, methods, all)) in agg {
                    let mut e = edge(from.clone(), idx.units[t].id.clone(), EdgeKind::Calls, fi, line, layer);
                    e.dynamic = guard;
                    e.guards = all;
                    e.count = count;
                    let shown: Vec<_> = methods.iter().take(8).cloned().collect();
                    e.detail = Some(if methods.len() > 8 {
                        format!("{} …(+{})", shown.join(", "), methods.len() - 8)
                    } else {
                        shown.join(", ")
                    });
                    push_edge(&mut edges, e);
                }
            }
            Parsed::Deploy(_) | Parsed::Db(_) | Parsed::Entity(_) | Parsed::Enumeration(_) | Parsed::Utility(_) => {}
        }
    }

    // Client includes also feed the paired projection.
    let mut implicit_seen: HashSet<(String, String)> = HashSet::new();
    let uses: Vec<(String, String)> = edges
        .iter()
        .filter(|e| e.kind == EdgeKind::UsesProjection)
        .map(|e| (e.from.clone(), e.to.clone()))
        .collect();
    // Each client's includes, in edge order (looked up once, not per client: that was quadratic).
    let mut includes_of: HashMap<&str, Vec<usize>> = HashMap::new();
    for e in edges.iter().filter(|e| e.kind == EdgeKind::Include) {
        includes_of.entry(e.from.as_str()).or_default().push(e.id);
    }
    let includes_of: HashMap<String, Vec<Edge>> =
        includes_of.into_iter().map(|(k, v)| (k.to_string(), v.into_iter().map(|i| edges[i].clone()).collect())).collect();
    for (client, proj) in uses {
        for inc in includes_of.get(&client).into_iter().flatten() {
            if implicit_seen.insert((proj.clone(), inc.to.clone())) {
                let mut e = edge(proj.clone(), inc.to.clone(), EdgeKind::ImplicitInclude, inc.file, inc.line, inc.layer);
                e.dynamic = inc.dynamic.clone();
                push_edge(&mut edges, e);
            }
        }
    }
    // Projection → plsvc.
    for u in &idx.units {
        if u.kind != UnitKind::Projection {
            continue;
        }
        if let Some(&s) = unit_map.get(&(UnitKind::Plsvc, u.name.to_ascii_uppercase())) {
            let svc = &idx.units[s];
            let f = svc.files[0];
            push_edge(
                &mut edges,
                edge(u.id.clone(), svc.id.clone(), EdgeKind::Implements, f, 1, idx.files[f].root),
            );
        }
    }

    check()?;
    report("Linking declarations", 0, 0);
    // 5. Object resolution, preferring same unit, then what the unit can reach.
    let mut adjacency: HashMap<usize, Vec<usize>> = HashMap::new();
    for e in &edges {
        if matches!(
            e.kind,
            EdgeKind::Include | EdgeKind::UsesProjection | EdgeKind::ImplicitInclude | EdgeKind::Implements
        ) {
            adjacency.entry(id_index(&e.from)).or_default().push(id_index(&e.to));
        }
    }
    // Reachable units per unit, computed on demand and shared (Rc) instead of copied.
    let mut closure_cache: HashMap<usize, Rc<HashSet<usize>>> = HashMap::new();
    let mut closure = |u: usize| -> Rc<HashSet<usize>> {
        closure_cache
            .entry(u)
            .or_insert_with(|| {
                let mut seen = HashSet::new();
                let mut stack = vec![u];
                while let Some(n) = stack.pop() {
                    if seen.insert(n) {
                        if let Some(next) = adjacency.get(&n) {
                            stack.extend(next.iter().copied());
                        }
                    }
                }
                Rc::new(seen)
            })
            .clone()
    };
    // The clients and projections each unit ends up in. A fragment can use what the
    // projection including it brings in, without including that itself.
    let mut roots_of: HashMap<usize, Vec<usize>> = HashMap::new();
    for (ui, u) in idx.units.iter().enumerate() {
        if matches!(u.kind, UnitKind::Client | UnitKind::Projection) {
            for &r in closure(ui).iter() {
                roots_of.entry(r).or_default().push(ui);
            }
        }
    }
    let mut by_name: HashMap<String, Vec<usize>> = HashMap::new();
    for (oi, o) in idx.objects.iter().enumerate() {
        by_name.entry(o.name.to_ascii_uppercase()).or_default().push(oi);
    }
    let file_root: Vec<Layer> = idx.files.iter().map(|f| f.root).collect();
    // Finds the declaration a name in `from_unit` (a file in `from`) refers to: the same unit
    // first, then what the unit can reach, then what a client or projection the unit ends up
    // in can reach. Core code only sees Core.
    //
    // For an override (`for_override`) the base may also be anywhere, as agreed for the model,
    // and when `from` is Cust a Core declaration that is itself an override counts: the Cust
    // override layers over it, not over its base. Everything else is a plain declaration.
    let resolve = |objects: &[Object],
                   closure: &mut dyn FnMut(usize) -> Rc<HashSet<usize>>,
                   name: &str,
                   accept: &dyn Fn(&Object) -> bool,
                   from_unit: usize,
                   exclude: Option<usize>,
                   from: Layer,
                   for_override: bool|
     -> Option<usize> {
        let core_overrides = for_override && from == Layer::Cust;
        let cands: Vec<usize> = by_name
            .get(&name.to_ascii_uppercase())?
            .iter()
            .copied()
            .filter(|&c| {
                let o = &objects[c];
                Some(c) != exclude
                    && (from == Layer::Cust || file_root[o.file] == Layer::Core)
                    && (o.modifier.is_none() || core_overrides && file_root[o.file] == Layer::Core)
                    && accept(o)
            })
            .collect();
        if cands.is_empty() {
            return None;
        }
        let reach = closure(from_unit);
        let roots = roots_of.get(&from_unit).map(Vec::as_slice).unwrap_or_default();
        cands
            .into_iter()
            .filter_map(|c| {
                let u = id_index(&objects[c].unit);
                let rank = if u == from_unit {
                    0
                } else if reach.contains(&u) {
                    1
                } else if roots.iter().any(|&r| closure(r).contains(&u)) {
                    2
                } else if for_override {
                    3
                } else {
                    return None;
                };
                Some((rank, c))
            })
            .min_by_key(|&(rank, _)| rank)
            .map(|(_, c)| c)
    };

    // Overrides → base.
    let mut not_overrides: Vec<usize> = Vec::new();
    for oi in 0..idx.objects.len() {
        if idx.objects[oi].modifier.is_none() {
            continue;
        }
        let o = idx.objects[oi].clone();
        let from_unit = id_index(&o.unit);
        let group = kind_group(&o.kind).to_string();
        let is_plsql = o.section.is_none();
        let in_cust = idx.files[o.file].root == Layer::Cust;
        let base = resolve(
            &idx.objects,
            &mut closure,
            &o.name,
            &|c: &Object| {
                kind_group(&c.kind) == group
                    && c.section.is_none() == is_plsql
                    && (!is_plsql || c.unit == o.unit)
                    // A bound action overrides the one bound to the same entity.
                    && (c.target == o.target || !matches!(o.kind.as_str(), "action" | "function"))
            },
            from_unit,
            Some(oi),
            idx.files[o.file].root,
            true,
        );
        if base.is_none() && inherited_modifier.contains(&oi) {
            // Bound inside an `@Override entity` with no action of that name bound to the
            // base: a new action, which calls and references resolve to like any other.
            not_overrides.push(oi);
            continue;
        }
        if base.is_none() {
            // Below Core there is only generated code, and a pure Cust package can only
            // override what its own model generates.
            let pure_cust = idx.units[from_unit].origin == Layer::Cust;
            idx.objects[oi].base_generated = !in_cust
                || is_plsql && (pure_cust || GENERATED_METHODS.contains(&o.name.as_str()));
        }
        if let Some(b) = base {
            let origin = idx.files[idx.objects[b].file].root;
            idx.objects[oi].base = Some(idx.objects[b].id.clone());
            idx.objects[oi].base_origin = Some(origin);
            let mut e = edge(
                o.id.clone(),
                idx.objects[b].id.clone(),
                EdgeKind::Overrides,
                o.file,
                o.line,
                idx.files[o.file].root,
            );
            e.detail = o.modifier.clone();
            push_edge(&mut edges, e);
        }
    }
    for oi in not_overrides {
        idx.objects[oi].modifier = None;
    }

    // Database relations: tables and views, by upper-cased name. Where each is defined is
    // filled in from .views, .storage and .entity files further down.
    let mut relations: Vec<Relation> = Vec::new();
    let mut rel_map: HashMap<String, usize> = HashMap::new();
    let mut rel_id = |name: &str| -> String {
        let key = name.to_ascii_uppercase();
        let i = *rel_map.entry(key.clone()).or_insert_with(|| {
            relations.push(Relation {
                id: format!("r{}", relations.len()),
                kind: if key.ends_with("_TAB") { "table".into() } else { "view".into() },
                name: key.clone(),
                defs: Vec::new(),
            });
            relations.len() - 1
        });
        relations[i].id.clone()
    };

    // PL/SQL methods by (package or plsvc unit, NAME). An override is the effective
    // implementation, so calls land on it and follow `Overrides` down to the base.
    let mut methods: HashMap<(usize, String), Vec<usize>> = HashMap::new();
    for (oi, o) in idx.objects.iter().enumerate() {
        if o.section.is_none() {
            methods.entry((id_index(&o.unit), o.name.to_ascii_uppercase())).or_default().push(oi);
        }
    }
    let method_in = |unit: usize, name: &str| -> Option<usize> {
        let c = methods.get(&(unit, name.to_ascii_uppercase()))?;
        // Core and Cust can both override a method; the Cust one is on top.
        let is_override = |o: usize, layer: Layer| idx.objects[o].modifier.is_some() && idx.files[idx.objects[o].file].root == layer;
        c.iter()
            .copied()
            .find(|&o| is_override(o, Layer::Cust))
            .or_else(|| c.iter().copied().find(|&o| is_override(o, Layer::Core)))
            .or_else(|| c.first().copied())
    };
    // Core code only sees Core packages.
    let package_method = |target: &str, from: Layer| -> Option<usize> {
        let (pkg, m) = target.split_once('.')?;
        let &u = unit_map.get(&(UnitKind::Package, pkg.to_ascii_uppercase()))?;
        if from == Layer::Core && idx.units[u].origin != Layer::Core {
            return None;
        }
        method_in(u, m)
    };

    // A generated Get() / Get_<Attr>() evaluates each derived attribute it returns: it calls
    // what the attribute's DB_SQL_IMPLEMENTATION calls (`detail` names the attribute).
    for &(oi, f, ai) in &generated_reads {
        let Parsed::Entity(e) = &parsed[f] else { continue };
        let a = &e.attributes[ai];
        let layer = idx.files[f].root;
        let code = a.implementation.as_deref().unwrap_or("").replace(['\n', '\r'], " ");
        for (pkg, method) in plsql::calls_in(&code) {
            let Some(t) = package_method(&format!("{pkg}.{method}"), layer) else { continue };
            let mut ed = edge(idx.objects[oi].id.clone(), idx.objects[t].id.clone(), EdgeKind::Invokes, f, a.line, layer);
            ed.detail = Some(a.name.clone());
            push_edge(&mut edges, ed);
        }
    }

    // The entities each entityset is for: `assistant A using TaskVirtualSet` can call an action
    // bound to TaskVirtual.
    let mut entityset_for: HashMap<String, Vec<String>> = HashMap::new();
    for o in idx.objects.iter().filter(|o| o.kind == "entityset") {
        if let Some(t) = &o.target {
            entityset_for.entry(o.name.to_ascii_uppercase()).or_default().push(t.to_ascii_uppercase());
        }
    }
    // References, arrays, enumerations, fetch calls, `from =` and `call X()`.
    for (oi, r) in &pending_refs {
        let from_unit = id_index(&idx.objects[*oi].unit);
        let file = idx.objects[*oi].file;
        let layer = idx.files[file].root;
        let from_id = idx.objects[*oi].id.clone();
        let (to, kind) = match r.kind {
            RefKind::Enumeration => (
                resolve(&idx.objects, &mut closure, &r.target, &|c: &Object| c.kind == "enumeration", from_unit, None, layer, false)
                    .map(|t| idx.objects[t].id.clone()),
                EdgeKind::Enumeration,
            ),
            RefKind::Reference | RefKind::Array => (
                resolve(
                    &idx.objects,
                    &mut closure,
                    &r.target,
                    &|c: &Object| ENTITY_LIKE.contains(&c.kind.as_str()) && c.section == Some(Section::Projection),
                    from_unit,
                    None,
                    layer,
                    false,
                )
                .map(|t| idx.objects[t].id.clone()),
                if r.kind == RefKind::Array { EdgeKind::Array } else { EdgeKind::Reference },
            ),
            RefKind::Operation => (
                resolve(
                    &idx.objects,
                    &mut closure,
                    &r.target,
                    &|c: &Object| {
                        // An action bound to an entity is only callable from a command for that
                        // entity, or from something using an entityset for it.
                        let entity = idx.objects[*oi].target.as_deref();
                        let through_set = |e: &str, t: &str| {
                            entityset_for.get(&e.to_ascii_uppercase()).is_some_and(|v| v.iter().any(|x| x.eq_ignore_ascii_case(t)))
                        };
                        (c.kind == "action" || c.kind == "function")
                            && c.section == Some(Section::Projection)
                            && c.target.as_deref().is_none_or(|t| entity.is_some_and(|e| e.eq_ignore_ascii_case(t) || through_set(e, t)))
                    },
                    from_unit,
                    None,
                    layer,
                    false,
                )
                .map(|t| idx.objects[t].id.clone()),
                EdgeKind::CallsOperation,
            ),
            RefKind::Call => (package_method(&r.target, layer).map(|t| idx.objects[t].id.clone()), EdgeKind::Invokes),
            RefKind::Reads => (Some(rel_id(&r.target)), EdgeKind::Reads),
        };
        if let Some(to) = to {
            let mut e = edge(from_id, to, kind, file, r.line, layer);
            e.dynamic = r.dynamic.clone();
            e.detail = Some(r.name.clone());
            push_edge(&mut edges, e);
        }
    }

    // Projection action/function → .plsvc method. A projection's own plsvc first;
    // for a fragment, its own plsvc, then those of projections that include it.
    let mut plsvc_for: HashMap<usize, Vec<usize>> = HashMap::new();
    for (ui, u) in idx.units.iter().enumerate() {
        if !matches!(u.kind, UnitKind::Projection | UnitKind::Fragment) {
            continue;
        }
        if let Some(&s) = unit_map.get(&(UnitKind::Plsvc, u.name.to_ascii_uppercase())) {
            plsvc_for.entry(ui).or_default().push(s);
        }
    }
    let projections_with_svc: Vec<(usize, usize)> = idx
        .units
        .iter()
        .enumerate()
        .filter(|(_, u)| u.kind == UnitKind::Projection)
        .filter_map(|(ui, u)| unit_map.get(&(UnitKind::Plsvc, u.name.to_ascii_uppercase())).map(|&s| (ui, s)))
        .collect();
    for (p, s) in &projections_with_svc {
        for f in closure(*p).iter() {
            if *f != *p && idx.units[*f].kind == UnitKind::Fragment {
                let v = plsvc_for.entry(*f).or_default();
                if !v.contains(s) {
                    v.push(*s);
                }
            }
        }
    }
    for oi in 0..idx.objects.len() {
        let o = &idx.objects[oi];
        if o.section != Some(Section::Projection) || !(o.kind == "action" || o.kind == "function") {
            continue;
        }
        let candidates = plsvc_for.get(&id_index(&o.unit)).cloned().unwrap_or_default();
        let hit = [plsql::snake_name(&o.name), plsql::snake_name_grouped(&o.name)].iter().find_map(|snake| {
            candidates.iter().find_map(|&s| method_in(s, &format!("{snake}___")).or_else(|| method_in(s, snake)))
        });
        if let Some(t) = hit {
            let mut e = edge(o.id.clone(), idx.objects[t].id.clone(), EdgeKind::ImplementedBy, o.file, o.line, idx.files[o.file].root);
            e.detail = Some(idx.objects[t].name.clone());
            push_edge(&mut edges, e);
        }
    }

    // What `Xxx_API.Name` can be besides an indexed method: the package's own package-level
    // declarations, and what IFS generates into entity packages (see ENTITY_TEMPLATE).
    let mut package_names: HashMap<usize, HashSet<String>> = HashMap::new();
    for (fi, p) in parsed.iter().enumerate() {
        let Parsed::Plsql(p) = p else { continue };
        let Some(u) = file_unit(&idx, fi) else { continue };
        package_names.entry(u).or_default().extend(p.decls.iter().map(|(n, _)| n.to_ascii_uppercase()));
    }
    // Every package (entity, utility or enumeration) gets these constants and Init.
    for (u, unit) in idx.units.iter().enumerate() {
        if unit.kind == UnitKind::Package {
            let names = package_names.entry(u).or_default();
            names.extend(["LU_NAME_", "LU_TYPE_", "MODULE_", "INIT"].map(String::from));
            // Deployed Xxx_SYS packages also declare service_ (Core uses it unqualified).
            if unit.name.to_ascii_uppercase().ends_with("_SYS") {
                names.insert("SERVICE_".to_string());
            }
        }
    }
    for (&u, (states, lookup, enum_key)) in &entity_packages {
        let names = package_names.entry(u).or_default();
        names.extend(ENTITY_TEMPLATE.iter().chain(ENTITY_PRIVATE).map(|s| s.to_string()));
        names.extend(GENERATED_METHODS.iter().map(|s| s.to_ascii_uppercase()));
        if *lookup {
            names.extend(ENUMERATION_TEMPLATE.iter().map(|s| s.to_string()));
        }
        if *enum_key {
            names.extend(["EXIST_DB", "EXISTS_DB"].map(String::from));
        }
        if !states.is_empty() {
            names.extend(STATE_TEMPLATE.iter().map(|s| s.to_string()));
            names.extend(states.iter().filter(|s| !s.starts_with('{')).map(|s| format!("DB_{}", state_constant(s))));
        }
    }
    // Enumeration packages, by upper-cased package name: what IFS generates into each. Most
    // have no .plsql, so no unit.
    let mut enumerations: HashMap<String, HashSet<String>> = HashMap::new();
    for p in &parsed {
        let Parsed::Enumeration(e) = p else { continue };
        let Some((name, _)) = &e.name else { continue };
        let names = enumerations.entry(plsql::package_name(name).to_ascii_uppercase()).or_default();
        names.extend(ENUMERATION_TEMPLATE.iter().map(|s| s.to_string()));
        names.extend(e.values.iter().map(|v| format!("DB_{}", db_constant(&v.0, &v.1))));
        // Each subset S: Enumerate_S, Exist_S, Exists_S, and their _Db / _L (or _List) forms.
        for s in &e.subsets {
            let s = plsql::snake_name_grouped(s).to_ascii_uppercase();
            for verb in ["ENUMERATE", "EXIST", "EXISTS"] {
                for suffix in ["", "_DB", "_L", "_L_DB", "_LIST", "_LIST_DB"] {
                    names.insert(format!("{verb}_{s}{suffix}"));
                }
            }
        }
    }
    for (pkg, names) in &enumerations {
        if let Some(&u) = unit_map.get(&(UnitKind::Package, pkg.clone())) {
            package_names.entry(u).or_default().extend(names.iter().cloned());
        }
    }
    // A fragment's structures become `<Structure>_Rec` and `<Structure>_Arr` types in the
    // package named after the fragment (25R1: FiscalNoteEventsUtil.fragment's EventLine is
    // Fiscal_Note_Events_Util_API.Event_Line_Arr).
    for o in idx.objects.iter().filter(|o| o.kind == "structure") {
        let fu = &idx.units[id_index(&o.unit)];
        if fu.kind != UnitKind::Fragment {
            continue;
        }
        let Some(&u) = unit_map.get(&(UnitKind::Package, lu_package(&fu.name).to_ascii_uppercase())) else { continue };
        let s = plsql::snake_name_grouped(&o.name).to_ascii_uppercase();
        package_names.entry(u).or_default().extend([format!("{s}_REC"), format!("{s}_ARR")]);
    }
    // Methods per package unit, for "did you mean".
    let mut unit_methods: HashMap<&str, Vec<&str>> = HashMap::new();
    for o in idx.objects.iter().filter(|o| o.section.is_none()) {
        unit_methods.entry(o.unit.as_str()).or_default().push(o.name.as_str());
    }
    let mut unresolved_calls: Vec<Finding> = Vec::new();
    // A call to a package in the index that names nothing in it. Packages the index doesn't
    // have (enumerations, components outside the folders) aren't reported.
    let unresolved_call = |c: &plsql::Call, fi: usize, layer: Layer| -> Option<Finding> {
        if c.package.is_empty() {
            return None;
        }
        let up = c.method.to_ascii_uppercase();
        let from = idx.files[fi].unit.clone().unwrap_or_default();
        let close = match unit_map.get(&(UnitKind::Package, c.package.clone())) {
            Some(&u) => {
                if layer == Layer::Core && idx.units[u].origin != Layer::Core
                    || package_names.get(&u).is_some_and(|n| n.contains(&up))
                {
                    return None;
                }
                let methods = unit_methods.get(idx.units[u].id.as_str()).into_iter().flatten().map(|m| m.to_string());
                let generated = package_names.get(&u).into_iter().flatten().map(|n| display_name(n));
                closest(&c.method, methods.chain(generated))
            }
            None => {
                let names = enumerations.get(&c.package)?;
                if names.contains(&up) {
                    return None;
                }
                closest(&c.method, names.iter().map(|n| display_name(n)))
            }
        };
        Some(unresolved_call_finding(&idx, fi, c.line, &from, &c.package, &c.method, close.as_deref()))
    };

    // Method → method calls and method → table/view, aggregated per pair.
    for fi in 0..idx.files.len() {
        let Parsed::Plsql(p) = &parsed[fi] else { continue };
        let layer = idx.files[fi].root;
        let mut calls: BTreeMap<(usize, usize), (usize, usize)> = BTreeMap::new();
        for c in &p.calls {
            let Some(&from) = c.in_method.and_then(|m| method_objects.get(&(fi, m))) else { continue };
            let to = if c.package.is_empty() {
                method_in(id_index(idx.files[fi].unit.as_deref().unwrap_or("u0")), &c.method)
            } else {
                package_method(&format!("{}.{}", c.package, c.method), layer)
            };
            let Some(to) = to else {
                if let Some(f) = unresolved_call(c, fi, layer) {
                    unresolved_calls.push(f);
                }
                continue;
            };
            if to == from {
                continue;
            }
            let e = calls.entry((from, to)).or_insert((0, c.line));
            e.0 += 1;
        }
        for ((from, to), (count, line)) in calls {
            let mut e = edge(idx.objects[from].id.clone(), idx.objects[to].id.clone(), EdgeKind::Invokes, fi, line, layer);
            e.count = count;
            push_edge(&mut edges, e);
        }
        let mut reads: BTreeMap<(usize, String), (usize, usize)> = BTreeMap::new();
        for r in &p.reads {
            let Some(&from) = r.in_method.and_then(|m| method_objects.get(&(fi, m))) else { continue };
            let e = reads.entry((from, r.relation.clone())).or_insert((0, r.line));
            e.0 += 1;
        }
        for ((from, rel), (count, line)) in reads {
            let to = rel_id(&rel);
            let mut e = edge(idx.objects[from].id.clone(), to, EdgeKind::Reads, fi, line, layer);
            e.count = count;
            push_edge(&mut edges, e);
        }
    }

    // Views and tables: where each is defined, and what each view reads.
    let mut rel_defs: Vec<(String, RelationDef)> = Vec::new();
    let mut cols = analyze::Columns::default();
    // Each LU's generated view reads its generated table. A Cust entity's rename wins over
    // the Core one's; otherwise the names are the defaults (LU in snake case, plus _TAB).
    let mut entities: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for fi in 0..idx.files.len() {
        if let Parsed::Entity(entity::ParsedEntity { name: Some((lu, _)), .. }) = &parsed[fi] {
            entities.entry(lu.to_ascii_uppercase()).or_default().push(fi);
        }
    }
    let ent = |fi: usize| match &parsed[fi] {
        Parsed::Entity(e) => e,
        _ => unreachable!("only entity files are grouped"),
    };
    // The entity whose columns another one also has: BASED_ON (a subtype) or EXTEND.
    let inherits = |f: usize| ent(f).based_on.clone().or_else(|| ent(f).extends.clone());
    // Entities other entities are based on: parents of subtypes.
    let parents: HashSet<String> = entities
        .iter()
        .flat_map(|(lu, files)| files.iter().filter_map(move |&f| inherits(f).map(|b| b.to_ascii_uppercase()).filter(|b| b != lu)))
        .collect();
    for files in entities.values() {
        // An abstract LU has no generated table; its view is written in a .views file. The
        // property is a comma-separated list (`micro-cache-array,make-company-abstract` is not abstract).
        let is_abstract = |f: usize| ent(f).implementation.as_deref().is_some_and(|i| i.split(',').any(|t| t.trim() == "abstract"));
        if files.iter().any(|&f| is_abstract(f)) {
            continue;
        }
        let core = files.iter().copied().find(|&f| idx.files[f].root == Layer::Core);
        let cust = files.iter().copied().find(|&f| idx.files[f].root == Layer::Cust);
        let base = core.or(cust).expect("a group has at least one file");
        let pick = |view: bool| {
            [cust, core].into_iter().flatten().find_map(|f| entity_rename(ent(f), view).clone().map(|(n, l)| (n, f, l)))
        };
        let (lu, lu_line) = ent(base).name.clone().expect("grouped by name");
        // Both defaults come from the LU: renaming the view leaves the table as LU_TAB
        // (AccountingYear's view is ACC_YEAR, its table ACCOUNTING_YEAR_TAB).
        let snake = plsql::snake_name(&lu).to_ascii_uppercase();
        let (view, vfile, vline) = pick(true).unwrap_or((snake.clone(), base, lu_line));
        let (table, tfile, tline) = pick(false).unwrap_or((format!("{snake}_TAB"), base, lu_line));
        let (vid, tid) = (rel_id(&view), rel_id(&table));
        rel_defs.push((vid.clone(), RelationDef { file: vfile, line: vline, how: "generated view".into() }));
        rel_defs.push((tid.clone(), RelationDef { file: tfile, line: tline, how: "generated table".into() }));
        let mut e = edge(vid, tid, EdgeKind::Reads, tfile, tline, idx.files[tfile].root);
        e.detail = Some("generated".into());
        push_edge(&mut edges, e);

        // Columns: every attribute is a column of the view (an enumeration also `<COL>_DB`),
        // and of the table unless it is derived. A Cust attribute that Core's entity doesn't
        // have is a column Cust adds.
        let column = |name: &str| plsql::snake_name(name).to_ascii_uppercase();
        let core_cols: HashSet<String> = core.map_or(HashSet::new(), |f| ent(f).attributes.iter().map(|a| column(&a.name)).collect());
        for &f in files {
            for a in ent(f).attributes.iter().filter(|a| !a.name.is_empty()) {
                let col = column(&a.name);
                let source = analyze::ColumnSource { file: f, line: a.line, what: format!("attribute {} of {lu}", a.name) };
                let on = attribute_columns(a, &view, &table);
                let added = idx.files[f].root == Layer::Cust && !core_cols.contains(&col);
                for (rel, c) in on {
                    cols.known.entry(rel.clone()).or_default().entry(c.clone()).or_insert_with(|| source.clone());
                    if added {
                        cols.added.entry(rel).or_default().push((c, source.clone()));
                    }
                }
            }
        }
        // A subtype inherits the attributes of the entity it's based on (often abstract).
        let mut parent = files.iter().find_map(|&f| inherits(f)).filter(|b| !b.eq_ignore_ascii_case(&lu));
        let mut hops = 0;
        let mut states = files.iter().any(|&f| !ent(f).states.is_empty());
        while let Some(p) = parent.take() {
            hops += 1;
            let Some(pfiles) = entities.get(&p.to_ascii_uppercase()).filter(|_| hops <= 4) else { break };
            for &f in pfiles {
                for a in ent(f).attributes.iter().filter(|a| !a.name.is_empty()) {
                    let source = analyze::ColumnSource { file: f, line: a.line, what: format!("attribute {} of {p}", a.name) };
                    for (rel, c) in attribute_columns(a, &view, &table) {
                        cols.known.entry(rel).or_default().entry(c).or_insert_with(|| source.clone());
                    }
                }
            }
            states |= pfiles.iter().any(|&f| !ent(f).states.is_empty());
            parent = pfiles.iter().find_map(|&f| inherits(f)).filter(|b| !b.eq_ignore_ascii_case(&p));
        }
        // The columns every generated table and view has; the state ones with a state machine.
        let generated = analyze::ColumnSource { file: base, line: lu_line, what: format!("generated column of {lu}") };
        let mut standard = vec![(&view, "OBJID"), (&view, "OBJVERSION"), (&view, "OBJKEY"), (&table, "ROWVERSION"), (&table, "ROWKEY")];
        let objstate = files.iter().find_map(|&f| ent(f).objstate_column.clone()).unwrap_or_else(|| "ROWSTATE".into());
        if states {
            standard.extend([(&view, "OBJSTATE"), (&view, "OBJEVENTS"), (&view, "STATE"), (&table, objstate.as_str())]);
        }
        // A subtype shares its parent's table; rows are told apart by ROWTYPE (OBJTYPE in the view).
        if parents.contains(&lu.to_ascii_uppercase()) || files.iter().any(|&f| inherits(f).is_some_and(|b| !b.eq_ignore_ascii_case(&lu))) {
            standard.extend([(&table, "ROWTYPE"), (&view, "OBJTYPE")]);
        }
        for (rel, c) in standard {
            cols.known.entry(rel.clone()).or_default().entry(c.to_string()).or_insert_with(|| generated.clone());
        }
        cols.complete.insert(view.clone());
        // A table override without _TAB is an existing relation (DBA_SCHEDULER_JOBS), not generated.
        if table.ends_with("_TAB") {
            cols.complete.insert(table.clone());
        }
    }
    // A relation with a definition whose columns aren't listed (`SELECT *`) isn't complete.
    let mut partial: HashSet<String> = HashSet::new();
    let mut core_view_cols: HashMap<String, HashSet<String>> = HashMap::new();
    for fi in (0..idx.files.len()).filter(|&fi| idx.files[fi].root == Layer::Core) {
        if let Parsed::Db(d) = &parsed[fi] {
            for v in &d.views {
                if let Some(c) = &v.columns {
                    core_view_cols.entry(v.name.clone()).or_default().extend(c.iter().cloned());
                }
            }
        }
    }
    for fi in 0..idx.files.len() {
        let Parsed::Db(d) = &parsed[fi] else { continue };
        let layer = idx.files[fi].root;
        for (t, added) in &d.altered {
            let known = cols.known.entry(t.clone()).or_default();
            for c in added {
                known.entry(c.clone()).or_insert_with(|| analyze::ColumnSource { file: fi, line: 1, what: format!("column {c} added to {t}") });
            }
        }
        for t in &d.tables {
            let how = if t.temporary { "temporary table" } else { "table" };
            rel_defs.push((rel_id(&t.name), RelationDef { file: fi, line: t.line, how: how.into() }));
            let known = cols.known.entry(t.name.clone()).or_default();
            for c in &t.columns {
                known.entry(c.clone()).or_insert_with(|| analyze::ColumnSource { file: fi, line: t.line, what: format!("column {c} of table {}", t.name) });
            }
        }
        for v in &d.views {
            let vid = rel_id(&v.name);
            let how = v.modifier.as_ref().map_or("view".to_string(), |m| format!("view (@{m})"));
            rel_defs.push((vid.clone(), RelationDef { file: fi, line: v.line, how }));
            // A Cust @Override of a Core view adds the columns Core's version doesn't have.
            let core_cols = core_view_cols.get(&v.name);
            if v.columns.is_some() {
                cols.complete.insert(v.name.clone());
            } else {
                partial.insert(v.name.clone());
            }
            for c in v.columns.iter().flatten() {
                let source = analyze::ColumnSource { file: fi, line: v.line, what: format!("column {c} of view {}", v.name) };
                cols.known.entry(v.name.clone()).or_default().entry(c.clone()).or_insert_with(|| source.clone());
                if layer == Layer::Cust && v.modifier.is_some() && core_cols.is_some_and(|cc| !cc.contains(c)) {
                    cols.added.entry(v.name.clone()).or_default().push((c.clone(), source));
                }
            }
            for (r, line) in &v.reads {
                if *r != v.name {
                    push_edge(&mut edges, edge(vid.clone(), rel_id(r), EdgeKind::Reads, fi, *line, layer));
                }
            }
            let mut calls: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
            for (pkg, method, line) in &v.calls {
                if let Some(t) = package_method(&format!("{pkg}.{method}"), layer) {
                    calls.entry(t).or_insert((0, *line)).0 += 1;
                }
            }
            for (t, (count, line)) in calls {
                let mut e = edge(vid.clone(), idx.objects[t].id.clone(), EdgeKind::Invokes, fi, line, layer);
                e.count = count;
                push_edge(&mut edges, e);
            }
        }
    }

    // entityset for / client constructs bound to projection objects.
    for oi in 0..idx.objects.len() {
        let o = idx.objects[oi].clone();
        let Some(target) = &o.target else { continue };
        if o.section.is_none() || o.modifier.is_some() && o.kind == "entity" {
            continue; // `@Override entity X using Y` is a rename, not a binding
        }
        let from_unit = id_index(&o.unit);
        let (accept, kind): (Box<dyn Fn(&Object) -> bool>, EdgeKind) = if o.kind == "entityset" {
            (Box::new(|c: &Object| ENTITY_LIKE.contains(&c.kind.as_str())), EdgeKind::EntitysetFor)
        } else if o.kind == "entity" {
            (Box::new(|c: &Object| ENTITY_LIKE.contains(&c.kind.as_str())), EdgeKind::Binds)
        } else {
            (Box::new(|c: &Object| c.section == Some(Section::Projection)), EdgeKind::Binds)
        };
        if let Some(t) = resolve(&idx.objects, &mut closure, target, &*accept, from_unit, Some(oi), idx.files[o.file].root, false) {
            push_edge(
                &mut edges,
                edge(o.id.clone(), idx.objects[t].id.clone(), kind, o.file, o.line, idx.files[o.file].root),
            );
        }
    }
    cols.complete.retain(|r| !partial.contains(r));
    idx.edges = edges;
    for (id, d) in rel_defs {
        let r = &mut relations[id_index(&id)];
        r.kind = if d.how.contains("view") { "view" } else { "table" }.into();
        r.defs.push(d);
    }
    idx.relations = relations;

    check()?;
    report("Reading components", 0, 0);
    // 6. Components and deploy.ini connections.
    let mut comps: BTreeMap<String, Component> = BTreeMap::new();
    for (fi, f) in idx.files.iter().enumerate() {
        let c = comps.entry(f.component.clone()).or_insert_with(|| Component {
            name: f.component.clone(),
            has_core: false,
            has_cust: false,
            description: None,
            deploy_files: Vec::new(),
            connections: Vec::new(),
        });
        match f.root {
            Layer::Core => c.has_core = true,
            Layer::Cust => c.has_cust = true,
        }
        if let Parsed::Deploy(d) = &parsed[fi] {
            c.deploy_files.push(fi);
            if c.description.is_none() || f.root == Layer::Core {
                c.description = d.description.clone().or(c.description.take());
            }
            for (target, kind, line) in &d.connections {
                c.connections.push(Connection {
                    target: target.clone(),
                    kind: kind.clone(),
                    layer: f.root,
                    file: fi,
                    line: *line,
                });
            }
        }
    }
    idx.components = comps.into_values().collect();

    check()?;
    report("Checking rules", 0, 0);
    // 7. Findings.
    let mut findings = unresolved;
    findings.extend(unresolved_calls);
    findings.extend(analyze::run(&idx, &cols));
    let mut inputs = datatypes::Inputs { entities: Vec::new(), views: Vec::new(), tables: Vec::new() };
    for (fi, p) in parsed.iter().enumerate() {
        match p {
            Parsed::Entity(e) => inputs.entities.push((fi, e)),
            Parsed::Db(d) => {
                inputs.views.extend(d.views.iter().map(|v| (fi, v)));
                inputs.tables.extend(d.tables.iter().map(|t| (fi, t)));
            }
            _ => {}
        }
    }
    check()?;
    report("Checking datatypes", 0, 0);
    findings.extend(datatypes::run(&idx, inputs));
    check()?;
    if let Some(prev) = opts.prev_core {
        report("Comparing with previous Core", 0, 0);
        let mut notes = Vec::new();
        upgrade::run(&idx, prev, &mut findings, &mut notes);
        idx.notes.extend(notes);
    }
    for f in &mut findings {
        let cust_file = |fi: usize| idx.files[fi].root == Layer::Cust;
        f.involves_cust = f.location.as_ref().is_some_and(|l| cust_file(l.file))
            || f.edges.iter().any(|&e| cust_file(idx.edges[e].file))
            || f.evidence.iter().flat_map(|t| &t.steps).any(|s| cust_file(s.file))
            || f.nodes.iter().any(|n| match n.as_bytes().first() {
                Some(b'u') => idx.units[id_index(n)].origin == Layer::Cust,
                Some(b'o') => cust_file(idx.objects[id_index(n)].file),
                _ => false,
            });
    }
    findings.sort_by(|a, b| a.severity.cmp(&b.severity).then(a.rule.cmp(&b.rule)).then(a.message.cmp(&b.message)));
    for (i, f) in findings.iter_mut().enumerate() {
        f.id = format!("f{i}");
    }
    idx.findings = findings;
    // Freeing every parsed file takes a moment on a full Core; nothing waits for it.
    std::thread::spawn(move || drop(parsed));

    idx.stats.files = idx.files.len();
    idx.stats.units = idx.units.len();
    idx.stats.objects = idx.objects.len();
    idx.stats.edges = idx.edges.len();
    idx.stats.millis = start.elapsed().as_millis();
    Ok(idx)
}

/// The entity's own view name (`DB_VIEW_NAME`) or table name (`DB_TABLE_NAME`), if it sets one.
fn entity_rename(e: &entity::ParsedEntity, view: bool) -> &Option<(String, usize)> {
    if view {
        &e.view
    } else {
        &e.table
    }
}

fn unresolved_finding(idx: &Index, file: usize, line: usize, what: &str, name: &str, from: &str) -> Finding {
    let f = &idx.files[file];
    Finding {
        id: String::new(),
        severity: Severity::Warning,
        rule: if what == "fragment" { "UNRESOLVED_INCLUDE" } else { "UNRESOLVED_PROJECTION" }.into(),
        title: format!("{} not found", if what == "fragment" { "Included fragment" } else { "Projection" }),
        message: format!(
            "{} refers to {what} {name}, which isn't in either indexed folder.",
            f.rel_path
        ),
        nodes: vec![from.to_string()],
        edges: vec![],
        location: Some(Location { file, line }),
        suggestion: Some(Suggestion {
            summary: format!(
                "Check the spelling, or make sure the component that owns {name} is inside the Core or Cust folder."
            ),
            snippet: None,
            target: None,
        }),
        evidence: vec![],
        diff: None,
        upgrade: false,
        involves_cust: false,
    }
}

/// A generated method name as IFS writes it: at most 30 characters, cut before the suffix
/// (`Get_Plan_Manuf_Sup_On_Due_Date` + `_Db` → `Get_Plan_Manuf_Sup_On_Due_D_Db`).
fn generated_name(stem: String, suffix: &str) -> String {
    const MAX: usize = 30;
    if stem.len() + suffix.len() <= MAX {
        return stem + suffix;
    }
    let keep = MAX.saturating_sub(suffix.len()).min(stem.len());
    stem[..keep].to_string() + suffix
}

/// What IFS generates into every entity package besides the per-attribute getters, from the
/// entity template (25R1): methods, types and constants.
const ENTITY_TEMPLATE: &[&str] = &[
    "BOOLEAN_ARR", "BOOLEAN_ART", "CRUD_CREATE__", "CRUD_DEFAULT__", "CRUD_DELETE__", "CRUD_UPDATE__",
    "DES_OBJID_ARR", "EMPTY_ART", "ENTITY_DEC", "ENTITY_DRR", "ENTITY_PROJECTION_NAME_", "ENTITY_SMALL_DEC",
    "ENTITY_SMALL_DRR", "EXIST", "EXISTS", "GET", "GET_BY_ROWKEY", "GET_KEY_BY_ROWKEY", "GET_OBJKEY", "INIT",
    "LOCK__", "LU_NAME_", "LU_TYPE_", "MODIFY__", "MODULE_", "NEW__", "NUMBER_ARR", "PUBLIC_REC", "REMOVE__",
    "ROWKEY_EXIST", "STREAM_DATA_ARR", "STREAM_DATA_REC", "STREAM_INFO_REC", "STREAM_TEXT_DATA_REC", "TEXT_ARR",
];

/// `Commit Work Package` → `CommitWorkPackage` (each word capitalized, then joined).
fn capitalized_words(s: &str) -> String {
    s.split_whitespace()
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
        })
        .collect()
}

/// The constant IFS generates for an enumeration value: its `CONSTANT_NAME`, else its name in
/// upper snake case with capitals kept together (`DualPOReceipt` → `DUAL_PO_RECEIPT`,
/// `MACHINEGROUP` stays).
fn db_constant(name: &str, constant: &str) -> String {
    if !constant.is_empty() {
        return constant.to_ascii_uppercase();
    }
    plsql::snake_name_grouped(name).to_ascii_uppercase()
}

/// The constant IFS generates for a state: split before every capital, like event names
/// (`PO Created` → `P_O_CREATED`), except that a name with no lower-case letter stays as it
/// is (`WORKSTARTED`).
fn state_constant(name: &str) -> String {
    if !name.chars().any(|c| c.is_ascii_lowercase()) {
        return name.split_whitespace().collect::<Vec<_>>().join("_").to_ascii_uppercase();
    }
    plsql::snake_name(&capitalized_words(name)).to_ascii_uppercase()
}

/// What IFS generates into every enumeration package besides `DB_<VALUE>` (25R1).
const ENUMERATION_TEMPLATE: &[&str] = &[
    "DB_VALUE_TO_IDENTIFIER", "DECODE", "DECODE_LIST", "ENCODE", "ENCODE_LIST", "ENUMERATE",
    "ENUMERATE_CLIENT_AND_DB", "ENUMERATE_DB", "EXIST", "EXISTS", "EXISTS_DB", "EXISTS_LIST", "EXISTS_LIST_DB",
    "EXIST_DB", "EXIST_LIST", "EXIST_LIST_DB", "GET_CLIENT_VALUE", "GET_DB_VALUE", "IDENTIFIER_TO_DB_VALUE",
    "INIT", "LANGUAGE_REFRESHED", "LU_NAME_", "LU_TYPE_", "MODULE_",
];

/// Private methods IFS generates into entity packages that the package's own code calls
/// qualified (`Customer_Order_API.New___`), besides GENERATED_METHODS.
const ENTITY_PRIVATE: &[&str] = &[
    "NEW___", "MODIFY___", "REMOVE___", "GET_OBJECT_BY_KEYS___", "GET_OBJECT_BY_ID___", "GET_ID_VERSION_BY_KEYS___",
    "LOCK_BY_KEYS___", "LOCK_BY_ID___", "CHECK_VALIDITY___",
];

/// What a state machine adds to the entity package, besides `DB_<STATE>` and `<Event>__`.
const STATE_TEMPLATE: &[&str] = &[
    "GET_STATE", "GET_OBJSTATE", "FINITE_STATE_DECODE", "FINITE_STATE_DECODE__", "FINITE_STATE_ENCODE__",
    "FINITE_STATE_EVENTS__", "FINITE_STATE_INIT_", "ENUMERATE_EVENTS__", "ENUMERATE_STATES__",
    "ENUMERATE_STATES_DB__",
];

/// The view and table columns an entity attribute becomes: its view column (and `<COL>_DB` for
/// an enumeration or lookup), and its table column unless it's derived. `DB_VIEW_COLUMN_NAME`
/// and `DB_COLUMN_NAME` rename them.
fn attribute_columns(a: &crate::entity::Attribute, view: &str, table: &str) -> Vec<(String, String)> {
    let snake = plsql::snake_name(&a.name).to_ascii_uppercase();
    let view_col = a.view_column.clone().unwrap_or_else(|| snake.clone());
    let mut on = vec![(view.to_string(), view_col.clone())];
    if a.enumeration || a.datatype.as_deref().is_some_and(|d| d.eq_ignore_ascii_case("LOOKUP")) {
        on.push((view.to_string(), format!("{view_col}_DB")));
    }
    if !a.derived {
        on.push((table.to_string(), a.column.clone().unwrap_or(snake)));
    }
    on
}

/// Edit distance, case-insensitive, for "did you mean".
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<u8> = a.bytes().map(|c| c.to_ascii_uppercase()).collect();
    let b: Vec<u8> = b.bytes().map(|c| c.to_ascii_uppercase()).collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, &ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1; b.len() + 1];
        for (j, &cb) in b.iter().enumerate() {
            cur[j + 1] = (prev[j] + usize::from(ca != cb)).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The closest of `names` to `wanted`, if it's close enough to be a likely typo.
pub(crate) fn closest(wanted: &str, names: impl Iterator<Item = String>) -> Option<String> {
    let limit = (wanted.len() / 4).clamp(1, 4);
    names
        .map(|n| (distance(wanted, &n), n))
        .filter(|(d, _)| *d <= limit)
        .min_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, n)| n)
}

/// An upper-cased generated name as IFS spells it: `GET_OBJSTATE` → `Get_Objstate`,
/// `LU_NAME_` → `lu_name_`; `DB_` constants stay upper-case.
fn display_name(upper: &str) -> String {
    if upper.starts_with("DB_") {
        return upper.to_string();
    }
    if upper.ends_with('_') && !upper.ends_with("__") {
        return upper.to_ascii_lowercase();
    }
    upper
        .split('_')
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_string() + &c.as_str().to_ascii_lowercase()).unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("_")
}

fn unresolved_call_finding(idx: &Index, file: usize, line: usize, from: &str, package: &str, method: &str, close: Option<&str>) -> Finding {
    let f = &idx.files[file];
    let pkg = plsql_case(package);
    Finding {
        id: String::new(),
        severity: Severity::Warning,
        rule: "UNRESOLVED_CALL".into(),
        title: format!("{pkg}.{method} not found"),
        message: format!(
            "{} calls {pkg}.{method}, but {pkg} has no method, type, constant or variable named {method} in either indexed folder. Oracle will report it when the package is deployed.",
            f.rel_path
        ),
        nodes: vec![from.to_string()],
        edges: vec![],
        location: Some(Location { file, line }),
        suggestion: Some(Suggestion {
            summary: match close {
                Some(c) => format!("Did you mean {pkg}.{c}?"),
                None => format!("Check the name against {pkg} (`unit {pkg}` lists its methods)."),
            },
            snippet: None,
            target: None,
        }),
        evidence: vec![],
        diff: None,
        upgrade: false,
        involves_cust: false,
    }
}

/// `CUSTOMER_ORDER_API` → `Customer_Order_API`, `TRANSACTION_SYS` → `Transaction_SYS`.
fn plsql_case(package: &str) -> String {
    let mut out = String::new();
    for (i, w) in package.split('_').enumerate() {
        if i > 0 {
            out.push('_');
        }
        if ["API", "SYS", "RPI"].iter().any(|s| w.eq_ignore_ascii_case(s)) {
            out.push_str(&w.to_ascii_uppercase());
        } else {
            let mut c = w.chars();
            if let Some(f) = c.next() {
                out.push(f.to_ascii_uppercase());
                out.extend(c.map(|c| c.to_ascii_lowercase()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_follow_ifs() {
        assert_eq!(generated_name("Get_Plan_Manuf_Sup_On_Due_Date".into(), "_Db"), "Get_Plan_Manuf_Sup_On_Due_D_Db");
        assert_eq!(generated_name("Get_Order_No".into(), ""), "Get_Order_No");
        assert_eq!(db_constant("DualPOReceipt", ""), "DUAL_PO_RECEIPT");
        assert_eq!(db_constant("MACHINEGROUP", ""), "MACHINEGROUP");
        assert_eq!(db_constant("PurchasedRaw", "PURCHASED__RAW_"), "PURCHASED__RAW_");
        assert_eq!(state_constant("PO Created"), "P_O_CREATED");
        assert_eq!(state_constant("Partially Delivered"), "PARTIALLY_DELIVERED");
        assert_eq!(state_constant("WORKSTARTED"), "WORKSTARTED");
        assert_eq!(display_name("GET_OBJSTATE"), "Get_Objstate");
        assert_eq!(display_name("FINITE_STATE_DECODE__"), "Finite_State_Decode__");
        assert_eq!(display_name("LU_NAME_"), "lu_name_");
        assert_eq!(display_name("DB_RELEASED"), "DB_RELEASED");
    }

    #[test]
    fn suggests_only_close_names() {
        let names = || ["Get_Objstate", "Get_State", "Exist"].map(String::from).into_iter();
        assert_eq!(closest("Get_Objstat", names()).as_deref(), Some("Get_Objstate"));
        assert_eq!(closest("Remove_It", names()), None);
    }
}
