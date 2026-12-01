//! Loading a package: its manifest, its modules and its dependencies (`spec/modules.md` §1,
//! §7).
//!
//! A `.nv` file on its own is a package with one module. A directory is a package if it has
//! a `noev.toml`: each `.nv` file under its `src/` is a module named by its path, rooted at
//! `src/main.nv` (a program) or `src/lib.nv` (a library). Dependencies are other package
//! directories, given by `path`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use noev_syntax::ast::{Ast, ModuleId, PackageId};
use noev_syntax::{Diagnostic, SourceMap, Span, TokenKind};
use toml::de::{DeTable, DeValue};

/// Every source file of a package and its dependencies, parsed into one syntax tree.
pub struct Loaded {
    /// The files: manifests and modules.
    pub sources: SourceMap,
    /// The syntax tree of every module.
    pub ast: Ast,
    /// Errors in manifests, module names and syntax.
    pub diagnostics: Vec<Diagnostic>,
    /// Default target backend configured in the root package's `[target] backend = "…"`.
    pub default_backend: Option<String>,
}

/// Why nothing could be checked at all.
pub enum LoadError {
    /// A file or directory could not be read.
    Io(PathBuf, std::io::Error),
    /// The files are larger than 4 GiB together.
    TooLarge,
    /// The path is not a `.nv` file or a package.
    NotAPackage(PathBuf),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(path, error) => write!(f, "cannot read {}: {error}", path.display()),
            LoadError::TooLarge => write!(f, "the source files are larger than 4 GiB together"),
            LoadError::NotAPackage(path) => write!(
                f,
                "{} is not a package: it has no noev.toml",
                path.display()
            ),
        }
    }
}

/// Loads a single in-memory `.nv` source string (for stdin `-`, `-e`, `--doc`, or MCP).
pub fn load_inline(name: &str, text: String) -> Result<Loaded, LoadError> {
    let mut sources = SourceMap::default();
    let file_id = sources
        .add(name.to_string(), text)
        .map_err(|_| LoadError::TooLarge)?;
    let mut ast = Ast::new();
    let package = ast.add_package("main");
    let root = ast.package(package).root;
    let file = sources.file(file_id);
    let diagnostics = noev_syntax::parse_module(&mut ast, root, &file.text, file.start);
    ast.collect_root();
    Ok(Loaded {
        sources,
        ast,
        diagnostics,
        default_backend: None,
    })
}

/// Loads the `.nv` file or package directory at `path`.
pub fn load(path: &Path) -> Result<Loaded, LoadError> {
    load_with(path, &HashMap::new())
}

/// Loads the `.nv` file or package directory at `path`, with the files in `open` read from
/// there instead of from disk: the language server's open documents.
pub fn load_with(path: &Path, open: &HashMap<PathBuf, String>) -> Result<Loaded, LoadError> {
    let lock_path = if path.is_dir() {
        Some(path.join("noev.lock"))
    } else {
        None
    };
    let pinned = lock_path
        .as_deref()
        .and_then(read_lockfile)
        .unwrap_or_default();
    let had_lock = lock_path.as_deref().is_some_and(Path::is_file);
    let mut loader = Loader {
        open,
        loaded: Loaded {
            sources: SourceMap::default(),
            ast: Ast::new(),
            diagnostics: Vec::new(),
            default_backend: None,
        },
        packages: HashMap::new(),
        package_versions: HashMap::new(),
        stack: Vec::new(),
        manifest: 0,
        pinned,
        resolved_locks: Vec::new(),
        has_git_dep: false,
    };
    if path.is_dir() {
        loader.package(path, None)?;
    } else {
        let text = loader.read(path)?;
        let package = loader.loaded.ast.add_package("main");
        let root = loader.loaded.ast.package(package).root;
        loader.module(root, path, text)?;
    }
    if open.is_empty()
        && (loader.has_git_dep || had_lock)
        && !loader.resolved_locks.is_empty()
        && let Some(lp) = lock_path
    {
        let _ = write_lockfile(&lp, &loader.resolved_locks);
    }
    loader.loaded.ast.collect_root();
    Ok(loader.loaded)
}

/// Loads a package integration test file (`<pkg_dir>/tests/<name>.nv`) as the root package,
/// with the package at `pkg_dir` (if it is a library) available as a dependency under its name
/// (`spec/testing.md` §2).
pub fn load_integration_test(pkg_dir: &Path, test_file: &Path) -> Result<Loaded, LoadError> {
    let open = HashMap::new();
    let mut loader = Loader {
        open: &open,
        loaded: Loaded {
            sources: SourceMap::default(),
            ast: Ast::new(),
            diagnostics: Vec::new(),
            default_backend: None,
        },
        packages: HashMap::new(),
        package_versions: HashMap::new(),
        stack: Vec::new(),
        manifest: 0,
        pinned: HashMap::new(),
        resolved_locks: Vec::new(),
        has_git_dep: false,
    };
    let stem = test_file
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| valid_name(s))
        .unwrap_or("integration_test");
    let test_pkg = loader.loaded.ast.add_package(stem);
    let root = loader.loaded.ast.package(test_pkg).root;
    let text = loader.read(test_file)?;
    loader.module(root, test_file, text)?;

    // Read the host package's manifest to pick up `[package] name` and `[target] backend`,
    // and wire the library package as a dependency when `src/lib.nv` exists.
    let manifest_path = pkg_dir.join("noev.toml");
    if manifest_path.is_file() {
        let mtext = loader.read(&manifest_path)?;
        if let Ok(table) = DeTable::parse(&mtext) {
            let manifest = table.into_inner();
            if let Some((_, target_table)) = manifest.iter().find(|(k, _)| k.get_ref() == "target")
                && let DeValue::Table(t) = target_table.get_ref()
                && let Some((_, backend)) = t.iter().find(|(k, _)| k.get_ref() == "backend")
                && let DeValue::String(s) = backend.get_ref()
                && !s.is_empty()
            {
                loader.loaded.default_backend = Some(s.to_string());
            }
            if pkg_dir.join("src/lib.nv").is_file()
                && let Some((_, pkg_table)) =
                    manifest.iter().find(|(k, _)| k.get_ref() == "package")
                && let DeValue::Table(t) = pkg_table.get_ref()
                && let Some((_, name_val)) = t.iter().find(|(k, _)| k.get_ref() == "name")
                && let DeValue::String(pkg_name) = name_val.get_ref()
            {
                let requested = Requested {
                    name: pkg_name.to_string(),
                    span: Span::default(),
                    version_req: None,
                };
                if let Some(dep) = loader.package(pkg_dir, Some(&requested))? {
                    loader
                        .loaded
                        .ast
                        .add_dependency(test_pkg, &requested.name, dep);
                }
            }
        }
    }

    loader.loaded.ast.collect_root();
    Ok(loader.loaded)
}

/// The package directory a `.nv` file is in, if it is under a package's `src/`.
pub fn package_of(file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent()?;
    loop {
        if dir.file_name().is_some_and(|n| n == "src")
            && let Some(package) = dir.parent()
            && package.join("noev.toml").is_file()
        {
            return Some(package.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// Whether `name` can name a module or package: an identifier that is not a keyword.
fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name != "_"
        && TokenKind::keyword(name.as_bytes()).is_none()
        && !matches!(name, "pkg" | "super" | "std" | "core")
}

/// A dependency as its manifest gives it, for messages pointing at it.
struct Requested {
    /// Its name in the manifest.
    name: String,
    /// Where the manifest gives it.
    span: Span,
    /// Optional semver requirement (`version = "1.2"`).
    version_req: Option<(String, Span)>,
}

/// A resolved dependency recorded in `noev.lock`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct LockEntry {
    name: String,
    version: String,
    source: String,
    rev: Option<String>,
}

struct Loader<'o> {
    /// Files read from here instead of from disk.
    open: &'o HashMap<PathBuf, String>,
    loaded: Loaded,
    /// The packages loaded so far, by their directory.
    packages: HashMap<PathBuf, PackageId>,
    /// The `[package] version` of each loaded package directory, for diamond dep checks.
    package_versions: HashMap<PathBuf, Option<String>>,
    /// The packages being loaded, outermost first, to catch a cycle.
    stack: Vec<PathBuf>,
    /// The first offset of the manifest of the package whose modules are being loaded, for
    /// errors about files.
    manifest: u32,
    /// Existing pinned entries read from the root package's `noev.lock`, keyed by `(name, source)`.
    pinned: HashMap<(String, String), LockEntry>,
    /// Resolved dependencies collected during loading (for writing `noev.lock`).
    resolved_locks: Vec<LockEntry>,
    /// Whether any git dependency was used.
    has_git_dep: bool,
}

impl Loader<'_> {
    fn read(&self, path: &Path) -> Result<String, LoadError> {
        if let Some(text) = self.open.get(path) {
            return Ok(text.clone());
        }
        std::fs::read_to_string(path).map_err(|e| LoadError::Io(path.to_path_buf(), e))
    }

    fn error(&mut self, span: Span, message: impl Into<String>) {
        self.loaded
            .diagnostics
            .push(Diagnostic::error(span, message));
    }

    /// Adds `text`, the file at `path`, to the source map, and returns its first offset.
    fn add_file(&mut self, path: &Path, text: String) -> Result<u32, LoadError> {
        let id = self
            .loaded
            .sources
            .add(path.display().to_string(), text)
            .map_err(|_| LoadError::TooLarge)?;
        Ok(self.loaded.sources.file(id).start)
    }

    /// Parses `text`, the file at `path`, as the items of `module`. Returns the file's first
    /// offset.
    fn module(&mut self, module: ModuleId, path: &Path, text: String) -> Result<u32, LoadError> {
        let id = self
            .loaded
            .sources
            .add(path.display().to_string(), text)
            .map_err(|_| LoadError::TooLarge)?;
        let Loaded {
            sources,
            ast,
            diagnostics,
            ..
        } = &mut self.loaded;
        let file = sources.file(id);
        diagnostics.extend(noev_syntax::parse_module(
            ast, module, &file.text, file.start,
        ));
        Ok(file.start)
    }

    /// Loads the package in `dir`, which `requested` asks for if it is a dependency.
    fn package(
        &mut self,
        dir: &Path,
        requested: Option<&Requested>,
    ) -> Result<Option<PackageId>, LoadError> {
        let canonical = dir
            .canonicalize()
            .map_err(|e| LoadError::Io(dir.to_path_buf(), e))?;
        if self.stack.contains(&canonical) {
            if let Some(requested) = requested {
                let message = format!(
                    "the dependency `{}` depends back on this package: packages cannot \
                     depend on each other in a cycle",
                    requested.name
                );
                self.error(requested.span, message);
            }
            return Ok(None);
        }
        if let Some(&id) = self.packages.get(&canonical) {
            if let Some(req) = requested {
                let ver = self
                    .package_versions
                    .get(&canonical)
                    .and_then(|v| v.clone());
                self.check_version_req(req, ver.as_deref());
            }
            return Ok(Some(id));
        }
        let manifest_path = dir.join("noev.toml");
        if !manifest_path.is_file() {
            return match requested {
                Some(requested) => {
                    let message = format!(
                        "the dependency `{}` is not a package: {} has no noev.toml",
                        requested.name,
                        dir.display()
                    );
                    self.error(requested.span, message);
                    Ok(None)
                }
                None => Err(LoadError::NotAPackage(dir.to_path_buf())),
            };
        }
        let text = self.read(&manifest_path)?;
        let base = self.add_file(&manifest_path, text.clone())?;
        let at = |range: std::ops::Range<usize>| {
            Span::new(base + range.start as u32, base + range.end as u32)
        };
        let manifest = match DeTable::parse(&text) {
            Ok(table) => table.into_inner(),
            Err(error) => {
                let span = error.span().map_or(Span::new(base, base), at);
                self.error(span, format!("invalid noev.toml: {}", error.message()));
                return Ok(None);
            }
        };

        // `[package] name = "…"`.
        let package_table = manifest.iter().find(|(k, _)| k.get_ref() == "package");
        let name = match package_table.map(|(_, v)| v) {
            Some(value) => match value.get_ref() {
                DeValue::Table(table) => match table.iter().find(|(k, _)| k.get_ref() == "name") {
                    Some((_, name)) => match name.get_ref() {
                        DeValue::String(s) => {
                            if !valid_name(s) {
                                let message = format!(
                                    "`{s}` is not a valid package name: it must be a name \
                                         Noev code can write, such as `quantum_tools`"
                                );
                                self.error(at(name.span()), message);
                            }
                            Some(s.to_string())
                        }
                        _ => {
                            self.error(at(name.span()), "the package's name is a string");
                            None
                        }
                    },
                    None => {
                        self.error(at(value.span()), "`[package]` needs a `name`");
                        None
                    }
                },
                _ => {
                    self.error(at(value.span()), "`package` is a table: `[package]`");
                    None
                }
            },
            None => {
                self.error(Span::new(base, base), "noev.toml needs a `[package]` table");
                None
            }
        };
        let Some(name) = name else {
            return Ok(None);
        };

        // Optional `[package] version = "x.y.z"` checked against `requested.version_req`.
        let pkg_version: Option<String> = package_table
            .map(|(_, v)| v)
            .and_then(|v| match v.get_ref() {
                DeValue::Table(t) => t.iter().find(|(k, _)| k.get_ref() == "version"),
                _ => None,
            })
            .and_then(|(_, v)| match v.get_ref() {
                DeValue::String(s) => Some(s.to_string()),
                _ => {
                    self.error(at(v.span()), "`[package] version` must be a string");
                    None
                }
            });
        if let Some(req) = requested {
            self.check_version_req(req, pkg_version.as_deref());
        }

        // The root module: `src/main.nv` for a program, `src/lib.nv` for a library.
        let src = dir.join("src");
        let main = src.join("main.nv");
        let lib = src.join("lib.nv");
        let root_file = match (main.is_file(), lib.is_file()) {
            (true, true) => {
                let message = "a package has `src/main.nv` (a program) or `src/lib.nv` (a \
                               library), not both";
                self.error(Span::new(base, base), message);
                return Ok(None);
            }
            (true, false) if requested.is_some() => {
                let requested = requested.expect("checked");
                let message = format!(
                    "the dependency `{}` is a program (`src/main.nv`), not a library \
                     (`src/lib.nv`)",
                    requested.name
                );
                self.error(requested.span, message);
                return Ok(None);
            }
            (true, false) => main,
            (false, true) => lib,
            (false, false) => {
                let message = "a package needs `src/main.nv` (a program) or `src/lib.nv` (a \
                               library)";
                self.error(Span::new(base, base), message);
                return Ok(None);
            }
        };

        let id = self.loaded.ast.add_package(&name);
        self.packages.insert(canonical.clone(), id);
        self.package_versions.insert(canonical.clone(), pkg_version);
        self.stack.push(canonical);
        let root = self.loaded.ast.package(id).root;
        let text = self.read(&root_file)?;
        self.module(root, &root_file, text)?;
        self.manifest = base;
        self.modules(&src, root, true)?;

        // `[target] backend = "…"` (only on the root package).
        if requested.is_none()
            && let Some((_, target_table)) = manifest.iter().find(|(k, _)| k.get_ref() == "target")
        {
            match target_table.get_ref() {
                DeValue::Table(table) => {
                    if let Some((_, backend)) = table.iter().find(|(k, _)| k.get_ref() == "backend")
                    {
                        match backend.get_ref() {
                            DeValue::String(s) if !s.is_empty() => {
                                self.loaded.default_backend = Some(s.to_string());
                            }
                            _ => self.error(
                                at(backend.span()),
                                "`[target] backend` must be a non-empty string",
                            ),
                        }
                    }
                }
                _ => self.error(at(target_table.span()), "`target` is a table: `[target]`"),
            }
        }

        // `[dependencies] name = { path = "…" }` or `{ git = "…", rev/tag/branch = "…" }`.
        if let Some((_, deps)) = manifest.iter().find(|(k, _)| k.get_ref() == "dependencies") {
            match deps.get_ref() {
                DeValue::Table(deps) => {
                    for (dep_name, spec) in deps {
                        let dep_key = dep_name.get_ref().to_string();
                        if !valid_name(&dep_key) {
                            let message = format!("`{dep_key}` is not a valid package name");
                            self.error(at(dep_name.span()), message);
                            continue;
                        }
                        let mut path_val: Option<String> = None;
                        let mut git_val: Option<String> = None;
                        let mut git_rev: Option<String> = None;
                        let mut git_tag: Option<String> = None;
                        let mut git_branch: Option<String> = None;
                        let mut version_req: Option<(String, Span)> = None;
                        if let DeValue::Table(tbl) = spec.get_ref() {
                            for (k, v) in tbl {
                                if let DeValue::String(s) = v.get_ref() {
                                    match k.get_ref().as_ref() {
                                        "path" => path_val = Some(s.to_string()),
                                        "git" => git_val = Some(s.to_string()),
                                        "rev" => git_rev = Some(s.to_string()),
                                        "tag" => git_tag = Some(s.to_string()),
                                        "branch" => git_branch = Some(s.to_string()),
                                        "version" => {
                                            version_req = Some((s.to_string(), at(v.span())));
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let requested = Requested {
                            name: dep_key.clone(),
                            span: at(dep_name.span()),
                            version_req,
                        };
                        if let Some(git_url) = git_val {
                            self.has_git_dep = true;
                            let (lock_source, target_ref) = if let Some(r) = git_rev.as_deref() {
                                (format!("git+{git_url}?rev={r}"), Some(r))
                            } else if let Some(t) = git_tag.as_deref() {
                                (format!("git+{git_url}?tag={t}"), Some(t))
                            } else if let Some(b) = git_branch.as_deref() {
                                (format!("git+{git_url}?branch={b}"), Some(b))
                            } else {
                                (format!("git+{git_url}"), None)
                            };
                            let pinned_rev = self
                                .pinned
                                .get(&(dep_key.clone(), lock_source.clone()))
                                .and_then(|e| e.rev.as_deref());
                            match fetch_git_dep(&git_url, target_ref, pinned_rev) {
                                Ok((checkout_dir, resolved_sha)) => {
                                    let ver = read_pkg_version(&checkout_dir)
                                        .unwrap_or_else(|| "0.0.0".into());
                                    if let Some(dep) =
                                        self.package(&checkout_dir, Some(&requested))?
                                    {
                                        self.loaded.ast.add_dependency(id, &requested.name, dep);
                                        self.resolved_locks.push(LockEntry {
                                            name: dep_key,
                                            version: ver,
                                            source: lock_source,
                                            rev: Some(resolved_sha),
                                        });
                                    }
                                }
                                Err(err) => {
                                    self.error(
                                        at(spec.span()),
                                        format!("cannot fetch git dependency `{dep_key}`: {err}"),
                                    );
                                }
                            }
                            continue;
                        }
                        let Some(path) = path_val else {
                            let message = if matches!(spec.get_ref(), DeValue::String(_)) {
                                "packages from a registry are not supported yet; give a local \
                                 `path` or `git` URL, as in `{ path = \"../qlib\" }`"
                            } else {
                                "a dependency needs a `path` or `git` URL, as in \
                                 `{ path = \"../qlib\" }` or `{ git = \"…\", tag = \"v0.1.0\" }`"
                            };
                            self.error(at(spec.span()), message);
                            continue;
                        };
                        let dep_dir = dir.join(&path);
                        let ver = read_pkg_version(&dep_dir).unwrap_or_else(|| "0.0.0".into());
                        if let Some(dep) = self.package(&dep_dir, Some(&requested))? {
                            self.loaded.ast.add_dependency(id, &requested.name, dep);
                            self.resolved_locks.push(LockEntry {
                                name: dep_key,
                                version: ver,
                                source: format!("path+{path}"),
                                rev: None,
                            });
                        }
                    }
                }
                _ => self.error(
                    at(deps.span()),
                    "`dependencies` is a table: `[dependencies]`",
                ),
            }
        }
        self.stack.pop();
        Ok(Some(id))
    }

    fn check_version_req(&mut self, req: &Requested, pkg_version: Option<&str>) {
        let Some((req_str, req_span)) = &req.version_req else {
            return;
        };
        match pkg_version {
            Some(ver_str) => match (SemVer::parse(ver_str), parse_version_req(req_str)) {
                (Some(ver), Some(preds)) => {
                    if !preds.iter().all(|p| p.matches(&ver)) {
                        self.error(
                            *req_span,
                            format!(
                                "dependency `{}` has version `{ver_str}`, which does not satisfy `{req_str}`",
                                req.name
                            ),
                        );
                    }
                }
                (None, _) => {
                    self.error(
                        *req_span,
                        format!(
                            "dependency `{}` has invalid semver version `{ver_str}`",
                            req.name
                        ),
                    );
                }
                (_, None) => {
                    self.error(
                        *req_span,
                        format!("invalid version requirement `{req_str}`"),
                    );
                }
            },
            None => {
                self.error(
                    *req_span,
                    format!(
                        "dependency `{}` has no `[package] version` to satisfy `{req_str}`",
                        req.name
                    ),
                );
            }
        }
    }

    /// Loads the modules in the directory `dir`, inside `parent`. In `src/` itself, `main.nv`
    /// and `lib.nv` are the root module, already loaded. Reads files in parallel across bounded
    /// worker threads when multiple modules are present (`spec/modules.md` §8).
    fn modules(&mut self, dir: &Path, parent: ModuleId, is_src: bool) -> Result<(), LoadError> {
        let mut pending: Vec<(ModuleId, PathBuf)> = Vec::new();
        let mut visited_dirs = std::collections::HashSet::new();
        if let Ok(canon) = dir.canonicalize() {
            visited_dirs.insert(canon);
        }
        self.discover_modules(dir, parent, is_src, &mut visited_dirs, &mut pending)?;
        if pending.len() <= 1 {
            for (module, path) in pending {
                let text = self.read(&path)?;
                self.module(module, &path, text)?;
            }
            return Ok(());
        }
        let open = self.open;
        let workers = std::thread::available_parallelism()
            .map_or(4, |n| n.get())
            .min(pending.len());
        let chunk_size = pending.len().div_ceil(workers);
        let results: Vec<Result<(ModuleId, PathBuf, String), LoadError>> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = pending
                    .chunks(chunk_size)
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut out = Vec::with_capacity(chunk.len());
                            for (module, path) in chunk {
                                let text = if let Some(t) = open.get(path) {
                                    Ok(t.clone())
                                } else {
                                    std::fs::read_to_string(path)
                                        .map_err(|e| LoadError::Io(path.clone(), e))
                                };
                                out.push(text.map(|t| (*module, path.clone(), t)));
                            }
                            out
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .flat_map(|h| h.join().expect("module reader thread panicked"))
                    .collect()
            });
        for item in results {
            let (module, path, text) = item?;
            self.module(module, &path, text)?;
        }
        Ok(())
    }

    fn discover_modules(
        &mut self,
        dir: &Path,
        parent: ModuleId,
        is_src: bool,
        visited_dirs: &mut std::collections::HashSet<PathBuf>,
        out: &mut Vec<(ModuleId, PathBuf)>,
    ) -> Result<(), LoadError> {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .map_err(|e| LoadError::Io(dir.to_path_buf(), e))?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<_, _>>()
            .map_err(|e| LoadError::Io(dir.to_path_buf(), e))?;
        entries.sort();
        // `a.nv` and the directory `a/` are one module.
        let mut modules: HashMap<String, ModuleId> = HashMap::new();
        for path in entries {
            let is_file = path.extension().is_some_and(|e| e == "nv") && path.is_file();
            if !is_file && !path.is_dir() {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_string();
            if is_src && is_file && (stem == "main" || stem == "lib") {
                continue;
            }
            let module = match modules.get(&stem) {
                Some(&m) => m,
                None => {
                    let m = self.loaded.ast.add_module(parent, &stem);
                    modules.insert(stem.clone(), m);
                    if !valid_name(&stem) {
                        let message = format!(
                            "{} is not a valid module name: a module is named as Noev code \
                             writes it, such as `ladder.nv` or `circuits/`",
                            path.display()
                        );
                        self.error(Span::new(self.manifest, self.manifest), message);
                    }
                    m
                }
            };
            if is_file {
                out.push((module, path));
            } else {
                if let Ok(canon) = path.canonicalize()
                    && !visited_dirs.insert(canon)
                {
                    continue;
                }
                self.discover_modules(&path, module, false, visited_dirs, out)?;
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Semver parsing & Cargo-style version requirement matching
// ---------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    /// Optional pre-release suffix (`1.0.0-alpha.1` -> `Some("alpha.1")`).
    pre: Option<String>,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)) {
            Ordering::Equal => match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => {
                    for (pa, pb) in a.split('.').zip(b.split('.')) {
                        let ord = match (pa.parse::<u64>(), pb.parse::<u64>()) {
                            (Ok(na), Ok(nb)) => na.cmp(&nb),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => pa.cmp(pb),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    a.split('.').count().cmp(&b.split('.').count())
                }
            },
            ord => ord,
        }
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl SemVer {
    fn parse(s: &str) -> Option<Self> {
        let without_build = s.trim().split('+').next()?;
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
            Some(_) => return None,
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().map_or(Some(0), |p| p.parse().ok())?;
        let patch = parts.next().map_or(Some(0), |p| p.parse().ok())?;
        if parts.next().is_some() {
            return None;
        }
        Some(SemVer {
            major,
            minor,
            patch,
            pre,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Caret(u8),
    Tilde(u8),
    Eq,
    Gt,
    Ge,
    Lt,
    Le,
}

#[derive(Clone, Debug)]
struct VersionPred {
    op: Op,
    ver: SemVer,
}

impl VersionPred {
    fn matches(&self, v: &SemVer) -> bool {
        match self.op {
            Op::Eq => *v == self.ver,
            Op::Gt => *v > self.ver,
            Op::Ge => *v >= self.ver,
            Op::Lt => *v < self.ver,
            Op::Le => *v <= self.ver,
            Op::Caret(parts) => {
                if *v < self.ver {
                    return false;
                }
                let upper = if self.ver.major > 0 {
                    SemVer {
                        major: self.ver.major.saturating_add(1),
                        minor: 0,
                        patch: 0,
                        pre: None,
                    }
                } else if self.ver.minor > 0 || parts == 2 {
                    SemVer {
                        major: 0,
                        minor: self.ver.minor.saturating_add(1),
                        patch: 0,
                        pre: None,
                    }
                } else if parts == 1 {
                    SemVer {
                        major: 1,
                        minor: 0,
                        patch: 0,
                        pre: None,
                    }
                } else {
                    SemVer {
                        major: 0,
                        minor: 0,
                        patch: self.ver.patch.saturating_add(1),
                        pre: None,
                    }
                };
                *v < upper
            }
            Op::Tilde(parts) => {
                if *v < self.ver {
                    return false;
                }
                let upper = if parts == 1 {
                    SemVer {
                        major: self.ver.major.saturating_add(1),
                        minor: 0,
                        patch: 0,
                        pre: None,
                    }
                } else {
                    SemVer {
                        major: self.ver.major,
                        minor: self.ver.minor.saturating_add(1),
                        patch: 0,
                        pre: None,
                    }
                };
                *v < upper
            }
        }
    }
}

fn parse_version_req(req: &str) -> Option<Vec<VersionPred>> {
    let mut preds = Vec::new();
    for raw in req.split(',') {
        let s = raw.trim();
        if s.is_empty() {
            return None;
        }
        let (op_kind, rest) = if let Some(r) = s.strip_prefix(">=") {
            ("ge", r.trim())
        } else if let Some(r) = s.strip_prefix("<=") {
            ("le", r.trim())
        } else if let Some(r) = s.strip_prefix('>') {
            ("gt", r.trim())
        } else if let Some(r) = s.strip_prefix('<') {
            ("lt", r.trim())
        } else if let Some(r) = s.strip_prefix('=') {
            ("eq", r.trim())
        } else if let Some(r) = s.strip_prefix('~') {
            ("tilde", r.trim())
        } else if let Some(r) = s.strip_prefix('^') {
            ("caret", r.trim())
        } else {
            ("caret", s)
        };
        let parts = rest.split(['-', '+']).next()?.split('.').count() as u8;
        let ver = SemVer::parse(rest)?;
        let op = match op_kind {
            "ge" => Op::Ge,
            "le" => Op::Le,
            "gt" => Op::Gt,
            "lt" => Op::Lt,
            "eq" => Op::Eq,
            "tilde" => Op::Tilde(parts),
            _ => Op::Caret(parts),
        };
        preds.push(VersionPred { op, ver });
    }
    (!preds.is_empty()).then_some(preds)
}

fn read_pkg_version(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("noev.toml")).ok()?;
    let table = DeTable::parse(&text).ok()?.into_inner();
    let (_, pkg) = table.iter().find(|(k, _)| k.get_ref() == "package")?;
    let DeValue::Table(t) = pkg.get_ref() else {
        return None;
    };
    let (_, ver) = t.iter().find(|(k, _)| k.get_ref() == "version")?;
    match ver.get_ref() {
        DeValue::String(s) => Some(s.to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------
// Git dependency cache & `noev.lock`
// ---------------------------------------------------------------------------------------

fn git_cache_root() -> PathBuf {
    if let Ok(custom) = std::env::var("NOEV_CACHE_DIR") {
        return PathBuf::from(custom).join("git");
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return PathBuf::from(xdg).join("noev/git");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".cache/noev/git");
    }
    std::env::temp_dir().join("noev-git-cache")
}

fn hash_key(s: &str) -> String {
    // Simple deterministic FNV-1a 64-bit hash for cache directory names.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

fn validate_git_url(url: &str) -> Result<(), String> {
    if url.is_empty() || url.starts_with('-') || url.chars().any(char::is_control) {
        return Err(format!("invalid git URL `{url}`"));
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("ext::") || lower.contains("::ext::") {
        return Err(format!("unsupported git transport in `{url}`"));
    }
    let allowed_scheme = lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("ssh://")
        || lower.starts_with("git://")
        || lower.starts_with("file://")
        || url.starts_with("git@")
        || Path::new(url).exists();
    if !allowed_scheme {
        return Err(format!(
            "unsupported git URL `{url}` (use https://, ssh://, git://, file://, or a local repository path)"
        ));
    }
    Ok(())
}

fn validate_git_ref(git_ref: &str) -> Result<(), String> {
    if git_ref.is_empty() || git_ref.starts_with('-') || git_ref.chars().any(char::is_control) {
        return Err(format!("invalid git reference `{git_ref}`"));
    }
    Ok(())
}

fn fetch_git_dep(
    url: &str,
    requested_ref: Option<&str>,
    pinned_rev: Option<&str>,
) -> Result<(PathBuf, String), String> {
    use std::process::Command;

    validate_git_url(url)?;
    if let Some(r) = requested_ref {
        validate_git_ref(r)?;
    }
    if let Some(r) = pinned_rev {
        validate_git_ref(r)?;
    }

    let cache_root = git_cache_root();
    std::fs::create_dir_all(&cache_root)
        .map_err(|e| format!("cannot create cache dir `{}`: {e}", cache_root.display()))?;
    let key = format!("{}@{}", url, pinned_rev.or(requested_ref).unwrap_or("HEAD"));
    let checkout = cache_root.join(hash_key(&key));
    if !checkout.join(".git").exists() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let tmp = cache_root.join(format!(
            ".tmp-{}-{}-{nanos}",
            std::process::id(),
            hash_key(&key)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        let out = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .args([
                "-c",
                "protocol.ext.allow=never",
                "clone",
                "--quiet",
                "--",
                url,
            ])
            .arg(&tmp)
            .output()
            .map_err(|e| format!("cannot run `git clone`: {e}"))?;
        if !out.status.success() {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        if let Err(e) = std::fs::rename(&tmp, &checkout) {
            let _ = std::fs::remove_dir_all(&tmp);
            if !checkout.join(".git").exists() {
                return Err(format!("cannot finalize git cache checkout: {e}"));
            }
        }
    }
    if let Some(target) = pinned_rev.or(requested_ref) {
        let out = Command::new("git")
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&checkout)
            .args([
                "-c",
                "protocol.ext.allow=never",
                "checkout",
                "--quiet",
                "--detach",
                target,
                "--",
            ])
            .output()
            .map_err(|e| format!("cannot run `git checkout`: {e}"))?;
        if !out.status.success() {
            // Try fetching first in case the remote updated.
            let _ = Command::new("git")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&checkout)
                .args([
                    "-c",
                    "protocol.ext.allow=never",
                    "fetch",
                    "--quiet",
                    "--all",
                    "--tags",
                ])
                .output();
            let retry = Command::new("git")
                .env("GIT_TERMINAL_PROMPT", "0")
                .current_dir(&checkout)
                .args([
                    "-c",
                    "protocol.ext.allow=never",
                    "checkout",
                    "--quiet",
                    "--detach",
                    target,
                    "--",
                ])
                .output()
                .map_err(|e| format!("cannot run `git checkout`: {e}"))?;
            if !retry.status.success() {
                return Err(String::from_utf8_lossy(&retry.stderr).trim().to_string());
            }
        }
    }
    let rev_out = Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(&checkout)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| format!("cannot run `git rev-parse HEAD`: {e}"))?;
    if !rev_out.status.success() {
        return Err(String::from_utf8_lossy(&rev_out.stderr).trim().to_string());
    }
    let sha = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();
    Ok((checkout, sha))
}

fn read_lockfile(path: &Path) -> Option<HashMap<(String, String), LockEntry>> {
    let text = std::fs::read_to_string(path).ok()?;
    let table = DeTable::parse(&text).ok()?.into_inner();
    let (_, pkgs) = table.iter().find(|(k, _)| k.get_ref() == "package")?;
    let DeValue::Array(arr) = pkgs.get_ref() else {
        return None;
    };
    let mut map = HashMap::new();
    for item in arr {
        let DeValue::Table(t) = item.get_ref() else {
            continue;
        };
        let get_str = |key: &str| {
            t.iter()
                .find(|(k, _)| k.get_ref() == key)
                .and_then(|(_, v)| match v.get_ref() {
                    DeValue::String(s) => Some(s.to_string()),
                    _ => None,
                })
        };
        if let (Some(name), Some(version), Some(source)) =
            (get_str("name"), get_str("version"), get_str("source"))
        {
            let rev = get_str("rev");
            map.insert(
                (name.clone(), source.clone()),
                LockEntry {
                    name,
                    version,
                    source,
                    rev,
                },
            );
        }
    }
    Some(map)
}

fn escape_toml_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn write_lockfile(path: &Path, entries: &[LockEntry]) -> std::io::Result<()> {
    use std::fmt::Write as _;
    let mut sorted: Vec<LockEntry> = entries.to_vec();
    sorted.sort_by(|a, b| a.name.cmp(&b.name).then(a.source.cmp(&b.source)));
    sorted.dedup();
    let mut out = String::from("# This file is automatically @generated by Noev.\nversion = 1\n");
    for e in sorted {
        let _ = writeln!(out, "\n[[package]]");
        let _ = writeln!(out, "name = \"{}\"", escape_toml_string(&e.name));
        let _ = writeln!(out, "version = \"{}\"", escape_toml_string(&e.version));
        let _ = writeln!(out, "source = \"{}\"", escape_toml_string(&e.source));
        if let Some(rev) = &e.rev {
            let _ = writeln!(out, "rev = \"{}\"", escape_toml_string(rev));
        }
    }
    std::fs::write(path, out)
}
