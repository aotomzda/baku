//! script.run's modules: psychoscript-std's module system (static and dynamic imports, live
//! bindings, one instance of each module per run) over ba's [`Loader`]. The builtins "bpy",
//! "mathutils", "bpy_extras.object_utils" and "bl_ops" are compiled once per process and shared by
//! every run (their compiled form is an immutable `Arc` in psychoscript); every other specifier
//! names a file under the module paths, read through an [`FsLoader`] (read-only, confined to the
//! paths, cached by path, size and modification time) with ba's resolution: a relative import from
//! a module resolves next to it, one from the program against its file's directory or else each
//! module path in order, and a bare `kit/rig.js` under each module path. Absolute specifiers, `..`
//! and symlinks that leave the paths are refused.
//!
//! A module system is kept per (module paths, program directory, source limits) in a bounded LRU
//! cache: the compiled user modules outlive a run, and the cache cannot grow without bound (the
//! builtins are shared, so they are held once, whatever the number of systems).

use psychoscript::CompiledModule;
use psychoscript::Limits;
use psychoscript_std::modules::{FsLoader, LoadedModule, ModuleLoader, Modules};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

/// Canonical module roots.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Roots(pub Vec<PathBuf>);

impl Roots {
    /// Canonicalise configured roots; a missing one is an error naming it.
    pub fn new(paths: &[PathBuf]) -> Result<Self, String> {
        paths
            .iter()
            .map(|p| {
                std::fs::canonicalize(p)
                    .map_err(|e| format!("module path '{}' is not readable: {e}", p.display()))
                    .and_then(|c| {
                        if c.is_dir() {
                            Ok(c)
                        } else {
                            Err(format!("module path '{}' is not a directory", p.display()))
                        }
                    })
            })
            .collect::<Result<_, _>>()
            .map(Roots)
    }

    /// A module's name relative to the root that holds it, for errors and stack traces.
    pub fn display(&self, name: &str) -> String {
        let path = Path::new(name);
        self.0
            .iter()
            .find_map(|root| path.strip_prefix(root).ok())
            .map(|rel| rel.to_string_lossy().replace('\\', "/"))
            .unwrap_or_else(|| name.to_string())
    }
}

const NO_MODULE_PATHS: &str =
    "no module paths are configured (script.run module_paths or config.script_module_paths)";

fn append_ext(path: &Path, ext: &str) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(ext);
    PathBuf::from(s)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// A specifier that names no path: a builtin, or a file under the module paths.
fn is_bare(spec: &str) -> bool {
    !spec.starts_with('.')
        && !spec.starts_with('/')
        && !spec.starts_with('\\')
        && !Path::new(spec).is_absolute()
}

/// Resolve `spec` imported from the file `from` (None: the program without a file). `Ok(None)`:
/// not a module file (a bare name such as `url`, left to psychoscript).
fn resolve(spec: &str, from: Option<&Path>, roots: &Roots) -> Result<Option<PathBuf>, String> {
    if !spec.starts_with('.') && !is_bare(spec) {
        return Err(format!(
            "import '{spec}': an absolute path is outside the module paths and refused; import relative to a module path"
        ));
    }
    let relative = !is_bare(spec);
    let bases: Vec<PathBuf> = match from {
        Some(file) if relative => vec![file.parent().unwrap_or(Path::new("")).to_path_buf()],
        // The program has no file of its own: a relative import from it resolves against each
        // module path in order, as a bare specifier does.
        _ => roots.0.clone(),
    };
    let mut escaped = false;
    for base in bases {
        let path = base.join(spec);
        let lex = lexical_normalize(&path);
        if !roots.0.iter().any(|root| lex.starts_with(root)) {
            escaped = true;
            continue;
        }
        let candidates = [
            path.clone(),
            append_ext(&path, ".js"),
            append_ext(&path, ".mjs"),
            path.join("index.js"),
        ];
        let Some(found) = candidates.iter().find(|c| c.is_file()) else {
            continue;
        };
        let canonical =
            std::fs::canonicalize(found).map_err(|e| format!("import '{spec}': {e}"))?;
        if !roots.0.iter().any(|root| canonical.starts_with(root)) {
            escaped = true;
            continue;
        }
        return Ok(Some(canonical));
    }
    if escaped {
        return Err(format!(
            "import '{spec}' resolves outside the module paths and is refused"
        ));
    }
    if relative {
        Err(format!("import '{spec}': module not found"))
    } else {
        Ok(None)
    }
}

/// What a run's file imports cost.
#[derive(Default, Debug, Clone)]
pub struct Stats {
    pub loaded: u64,
    pub cache_hits: u64,
    pub compile_ms: f64,
}

#[derive(Default)]
struct RunStats {
    /// Each module the run loaded, and whether its first load came from the cache.
    seen: HashMap<String, bool>,
    /// When each module given as source started compiling.
    compiling: HashMap<String, Instant>,
    compile_ms: f64,
}

/// The source bounds a run's module system works under, kept apart so the stub `script.run`
/// prepends to a program does not raise the limit a module file gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceLimits {
    /// The program's entry (its own source plus the runner's stub).
    pub entry: usize,
    /// One module file under the module paths.
    pub module: usize,
}

/// The headroom the builtin modules compile with: they are Baku's own code, and the bl_ops
/// operator table alone is past the 256 KiB a psychoscript module is compiled with by default.
/// Module files are still held to the caller's limit, by [`Loader`].
const BUILTIN_SOURCE_BYTES: usize = 4 << 20;

/// The builtin modules in dependency order, compiled once per process: the specifier an import
/// names each by, with its source.
fn builtins() -> &'static [(&'static str, String)] {
    super::script::builtin_sources()
}

/// The builtin modules compiled once per process, by specifier. Preparing them on their own module
/// system, in dependency order, means each is lowered and compiled here rather than on every run:
/// a `CompiledModule` is immutable and cloned as a pointer, so runs share one compilation of ~400
/// KiB of `bl_ops` instead of re-parsing it before their first statement.
type CompiledBuiltins = HashMap<&'static str, (CompiledModule, bool)>;

fn compiled_builtins() -> &'static Result<CompiledBuiltins, String> {
    static COMPILED: OnceLock<Result<CompiledBuiltins, String>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        struct BuiltinLoader {
            out: Mutex<CompiledBuiltins>,
        }
        impl ModuleLoader for BuiltinLoader {
            fn load(
                &self,
                _referrer: Option<&str>,
                specifier: &str,
            ) -> Result<Option<LoadedModule>, String> {
                let Some((id, source)) = builtins().iter().find(|(id, _)| *id == specifier) else {
                    return Ok(None);
                };
                Ok(Some(LoadedModule::Source {
                    id: (*id).to_string(),
                    code: source.clone(),
                    typescript: false,
                }))
            }

            fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
                if let Some((static_id, _)) = builtins().iter().find(|(name, _)| *name == id) {
                    self.out
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(*static_id, (module.clone(), has_tla));
                }
            }
        }
        let loader = Arc::new(BuiltinLoader {
            out: Mutex::new(HashMap::new()),
        });
        let system = Modules::from_arc(loader.clone()).with_limits(Limits {
            max_source_bytes: Some(BUILTIN_SOURCE_BYTES),
            ..Limits::default()
        });
        let entry: String = builtins()
            .iter()
            .map(|(id, _)| format!("import {id:?};\n"))
            .collect();
        system
            .prepare_entry(&entry, "<baku-builtins>", false)
            .map_err(|error| format!("builtin modules: {error}"))?;
        let compiled = loader.out.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (id, _) in builtins() {
            if !compiled.contains_key(id) {
                return Err(format!("builtin module '{id}' was not compiled"));
            }
        }
        Ok(compiled)
    })
}

/// ba's module loader: the builtins (compiled once, shared), then files under the module paths.
pub struct Loader {
    files: Option<FsLoader>,
    max_source_bytes: usize,
    /// The bytes of the module files this system has been given, for the cache's budget.
    cached_bytes: AtomicU64,
    stats: Mutex<RunStats>,
}

impl Loader {
    /// `entry` is the program's file, whose directory its own relative imports resolve against;
    /// `limits.module` bounds each module file it reads, before the file is read.
    pub fn new(roots: &Roots, entry: Option<&Path>, limits: SourceLimits) -> Self {
        let max_source_bytes = limits.module;
        let files = (!roots.0.is_empty()).then(|| {
            let roots_for = roots.clone();
            let entry = entry.map(Path::to_path_buf);
            FsLoader::in_roots(roots.0.clone())
                .with_bare_in_roots(true)
                .with_resolver(move |from, spec, _| {
                    let path = resolve(spec, from.or(entry.as_deref()), &roots_for)?;
                    // The size is checked before the loader reads the file: a 4 GiB "module" is
                    // refused from its metadata, never loaded into memory.
                    if let Some(path) = &path
                        && let Ok(meta) = std::fs::metadata(path)
                        && meta.len() > max_source_bytes as u64
                    {
                        return Err(format!(
                            "module \"{}\" is {} bytes, over config.script_max_source_bytes {}",
                            path.display(),
                            meta.len(),
                            max_source_bytes
                        ));
                    }
                    Ok(path)
                })
        });
        Self {
            files,
            max_source_bytes,
            cached_bytes: AtomicU64::new(0),
            stats: Mutex::default(),
        }
    }

    /// The bytes of module sources this system holds compiled, for the cache's budget.
    pub fn cached_bytes(&self) -> u64 {
        self.cached_bytes.load(Ordering::Relaxed)
    }

    /// Start counting a run's imports.
    pub fn begin(&self) {
        *self.stats.lock().unwrap_or_else(|e| e.into_inner()) = RunStats::default();
    }

    /// What the run's imports cost since [`Loader::begin`].
    pub fn stats(&self) -> Stats {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        Stats {
            loaded: stats.seen.len() as u64,
            cache_hits: stats.seen.values().filter(|hit| **hit).count() as u64,
            compile_ms: stats.compile_ms,
        }
    }
}

impl ModuleLoader for Loader {
    fn load(
        &self,
        referrer: Option<&str>,
        specifier: &str,
    ) -> Result<Option<LoadedModule>, String> {
        if builtins().iter().any(|(id, _)| *id == specifier) {
            let compiled = compiled_builtins().as_ref().map_err(Clone::clone)?;
            let (module, has_tla) = compiled
                .get(specifier)
                .ok_or_else(|| format!("builtin module '{specifier}' was not compiled"))?;
            return Ok(Some(LoadedModule::Compiled {
                id: specifier.to_string(),
                module: module.clone(),
                has_tla: *has_tla,
            }));
        }
        let Some(files) = &self.files else {
            return if is_bare(specifier) {
                Ok(None)
            } else {
                Err(format!("import '{specifier}': {NO_MODULE_PATHS}"))
            };
        };
        let loaded = files.load(referrer, specifier)?;
        if let Some(LoadedModule::Source { id, code, .. }) = &loaded {
            if code.len() > self.max_source_bytes {
                return Err(format!(
                    "module \"{id}\" is {} bytes, over config.script_max_source_bytes {}",
                    code.len(),
                    self.max_source_bytes
                ));
            }
            self.cached_bytes
                .fetch_add(code.len() as u64, Ordering::Relaxed);
        }
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        match &loaded {
            Some(LoadedModule::Source { id, .. }) => {
                stats.seen.entry(id.clone()).or_insert(false);
                stats.compiling.insert(id.clone(), Instant::now());
            }
            Some(LoadedModule::Compiled { id, .. }) => {
                stats.seen.entry(id.clone()).or_insert(true);
            }
            _ => {}
        }
        Ok(loaded)
    }

    fn on_compiled(&self, id: &str, module: &CompiledModule, has_tla: bool) {
        if let Some(files) = &self.files {
            files.on_compiled(id, module, has_tla);
        }
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(started) = stats.compiling.remove(id) {
            stats.compile_ms += started.elapsed().as_secs_f64() * 1000.0;
        }
    }
}

/// The most module systems kept (one per module paths, program directory and source limits).
const MAX_SYSTEMS: usize = 32;
/// The most bytes of compiled module state the cache holds across those systems. The builtins are
/// shared by all of them, so they are not counted per system.
const MAX_SYSTEM_BYTES: usize = 32 << 20;

/// Module paths, the program file's directory, the source limits.
type Key = (Vec<PathBuf>, Option<PathBuf>, usize, usize);

struct Entry {
    key: Key,
    modules: Modules,
    loader: Arc<Loader>,
}

#[derive(Default)]
struct Systems {
    /// Most recently used first.
    entries: Vec<Entry>,
}

impl Systems {
    fn insert(&mut self, entry: Entry) {
        self.entries.insert(0, entry);
        // Bounded by entries, then by bytes, keeping the most recent one whatever it holds: the
        // run that asked for it is about to use it.
        while self.entries.len() > MAX_SYSTEMS {
            self.entries.pop();
        }
        let mut bytes: usize = self
            .entries
            .iter()
            .map(|entry| entry.loader.cached_bytes() as usize)
            .sum();
        while self.entries.len() > 1 && bytes > MAX_SYSTEM_BYTES {
            let Some(dropped) = self.entries.pop() else {
                break;
            };
            bytes = bytes.saturating_sub(dropped.loader.cached_bytes() as usize);
        }
    }
}

/// The module system of runs with these module paths, program file and source limits: one per
/// combination while it fits the bounded cache, so compiled modules outlive the run.
pub fn modules(
    roots: &Roots,
    entry: Option<&Path>,
    limits: SourceLimits,
) -> (Modules, Arc<Loader>) {
    static CACHE: OnceLock<Mutex<Systems>> = OnceLock::new();
    let entry_dir = entry.and_then(Path::parent).map(Path::to_path_buf);
    let key: Key = (roots.0.clone(), entry_dir, limits.entry, limits.module);
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(index) = cache.entries.iter().position(|entry| entry.key == key) {
        let entry = cache.entries.remove(index);
        let out = (entry.modules.clone(), Arc::clone(&entry.loader));
        cache.entries.insert(0, entry);
        return out;
    }
    let loader = Arc::new(Loader::new(roots, entry, limits));
    let modules = Modules::from_arc(loader.clone()).with_limits(Limits {
        // The entry is the program plus the runner's stub; a module file is bounded by
        // `limits.module` in the loader, before it is read, so this only has to admit the entry.
        max_source_bytes: Some(limits.entry),
        ..Limits::default()
    });
    cache.insert(Entry {
        key,
        modules: modules.clone(),
        loader: Arc::clone(&loader),
    });
    (modules, loader)
}
