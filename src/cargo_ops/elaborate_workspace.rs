use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashSet, VecDeque},
    fs::File,
    io::{self, Read, Write},
    path::Path,
    rc::Rc,
};

use anyhow::anyhow;
use cargo::{
    CargoResult, GlobalContext,
    compiler::{CompileKind, RustcTargetData},
    ops::{self, Packages},
    resolver::{CliFeatures, ForceAllTargets, HasDevUnits},
    util::{VersionReqMatchMode, interning::InternedString},
    workspace::{Dependency, FeatureValue, Package, PackageId, Workspace, dependency::DepKind},
};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use tabwriter::TabWriter;
use toml::Value;

use super::{Options, pkg_status::*};

/// An elaborate workspace containing resolved dependencies and
/// the update status of packages
pub struct ElaborateWorkspace<'ela> {
    pub workspace: &'ela Workspace<'ela>,
    pub pkgs: FxHashMap<PackageId, Package>,
    pub pkg_deps: FxHashMap<PackageId, FxHashMap<PackageId, Dependency>>,
    /// Whether using workspace mode
    pub workspace_mode: bool,
    /// Names of workspace-level dependencies
    pub workspace_deps: HashSet<String>,
}

pub struct StatusEntry {
    pub parent: Option<PackageId>,
    pub package: PackageId,
    depth: i32,
    pub status: PkgStatus,
}

/// A struct to serialize to json with serde
#[derive(Serialize, Deserialize)]
pub struct CrateMetadata {
    pub crate_name: String,
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub workspace_dependencies: BTreeSet<Metadata>,
    pub dependencies: BTreeSet<Metadata>,
}

#[derive(Serialize, Deserialize, Eq, PartialEq)]
pub struct Metadata {
    pub name: String,
    pub project: String,
    pub compat: String,
    pub latest: String,
    pub kind: Option<String>,
    pub platform: Option<String>,
}

impl Ord for Metadata {
    fn cmp(&self, other: &Self) -> Ordering { self.name.cmp(&other.name) }
}

impl PartialOrd for Metadata {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

/// Load workspace dependency names from the workspace root Cargo.toml
pub fn load_workspace_dep_names(workspace_root: &Path) -> CargoResult<HashSet<String>> {
    let cargo_toml = workspace_root.join("Cargo.toml");

    if !cargo_toml.is_file() {
        return Ok(HashSet::new());
    }

    let mut buf = String::new();
    File::open(&cargo_toml)?.read_to_string(&mut buf)?;
    let root: Value = ::toml::from_str(&buf)?;

    let ws_deps = root
        .get("workspace")
        .and_then(|ws| ws.get("dependencies"))
        .and_then(|deps| deps.as_table())
        .map(|table| table.keys().cloned().collect())
        .unwrap_or_default();

    Ok(ws_deps)
}

impl<'ela> ElaborateWorkspace<'ela> {
    /// Elaborate a `Workspace`
    pub fn from_workspace(
        workspace: &'ela Workspace<'_>,
        options: &Options,
        workspace_deps: HashSet<String>,
    ) -> CargoResult<ElaborateWorkspace<'ela>> {
        // new in cargo 0.54.0
        let flag_features: BTreeSet<FeatureValue> = options
            .features
            .iter()
            .map(|feature| FeatureValue::new(InternedString::from(feature)))
            .collect();
        let specs = Packages::All(Vec::new()).to_package_id_specs(workspace)?;

        let cli_features = CliFeatures {
            features: Rc::new(flag_features),
            all_features: options.all_features(),
            uses_default_features: options.no_default_features(),
        };

        // The CompileKind, this has no target since it's the temp workspace
        // targets are blank since we don't need to fully build for the targets
        // to get the dependencies
        let compile_kind = CompileKind::from_requested_targets(workspace.gctx(), &[])?;
        let mut target_data = RustcTargetData::new(workspace, &compile_kind)?;
        let ws_resolve = ops::resolve_ws_with_opts(
            workspace,
            &mut target_data,
            &compile_kind,
            &cli_features,
            &specs,
            HasDevUnits::Yes,
            ForceAllTargets::Yes,
            false,
        )?;
        let packages = ws_resolve.pkg_set;
        let resolve = ws_resolve
            .workspace_resolve
            .expect("Error getting workspace resolved");
        let mut pkgs = FxHashMap::default();
        let mut pkg_deps = FxHashMap::default();
        for pkg in packages.get_many(packages.package_ids())? {
            let pkg_id = pkg.package_id();
            pkgs.insert(pkg_id, pkg.clone());
            let deps = pkg.dependencies();
            let mut dep_map = FxHashMap::default();
            for (dep_id, _) in resolve.deps(pkg_id) {
                let mut matches = deps
                    .iter()
                    .filter(|d| d.matches_id(dep_id, VersionReqMatchMode::Default));
                let Some(first) = matches.next() else {
                    continue;
                };
                // A package ID can be declared under multiple dependency kinds.
                // Keep dev-only edges for temporary manifest construction, but
                // don't let one hide a normal or build dependency in the
                // report.
                let dep =
                    if options.exclude_dev_dependencies && first.kind() == DepKind::Development {
                        matches
                            .find(|d| d.kind() != DepKind::Development)
                            .unwrap_or(first)
                    } else {
                        first
                    };
                dep_map.insert(dep_id, dep.clone());
            }
            pkg_deps.insert(pkg_id, dep_map);
        }

        Ok(ElaborateWorkspace {
            workspace,
            pkgs,
            pkg_deps,
            workspace_mode: options.workspace || workspace.current().is_err(),
            workspace_deps,
        })
    }

    /// Filter edges before queuing their subtrees, not just the final rows.
    fn report_dependencies(
        &self,
        parent: PackageId,
        options: &Options,
    ) -> impl Iterator<Item = PackageId> {
        self.pkg_deps
            .get(&parent)
            .into_iter()
            .flatten()
            .filter(move |(_, dep)| {
                !options.exclude_dev_dependencies || dep.kind() != DepKind::Development
            })
            .map(|(&id, _)| id)
    }

    /// Determine root package based on current workspace and CLI options
    pub fn determine_root(&self, options: &Options) -> CargoResult<PackageId> {
        if let Some(ref root_name) = options.root {
            if let Ok(workspace_root) = self.workspace.current() {
                if root_name == workspace_root.name().as_str() {
                    Ok(workspace_root.package_id())
                } else {
                    for direct_dep in self.report_dependencies(workspace_root.package_id(), options)
                    {
                        if direct_dep.name().as_str() == root_name {
                            return Ok(direct_dep);
                        }
                    }
                    Err(anyhow!(
                        "Root is neither the workspace root nor a direct dependency",
                    ))
                }
            } else {
                Err(anyhow!(
                    "--root is not allowed when running against a virtual manifest",
                ))
            }
        } else {
            Ok(self.workspace.current()?.package_id())
        }
    }

    /// Find a member based on member name
    fn find_member(&self, member: PackageId) -> CargoResult<PackageId> {
        for m in self.workspace.members() {
            // members with the same name in a workspace is not allowed
            // even with different paths
            if member.name() == m.name() {
                return Ok(m.package_id());
            }
        }
        Err(anyhow!("Workspace member {} not found", member.name()))
    }

    /// Find a contained package, which is a member or dependency inside the
    /// workspace
    fn find_contained_package(&self, name: &str) -> CargoResult<PackageId> {
        let root_path = self.workspace.root();
        for (pkg_id, pkg) in &self.pkgs {
            if pkg.manifest_path().starts_with(root_path) && pkg.name().as_str() == name {
                return Ok(*pkg_id);
            }
        }
        Err(anyhow!("Cannot find package {} in workspace", name))
    }

    /// Find a direct dependency of a contained package
    pub fn find_direct_dependency(
        &self,
        dependency_name: &str,
        dependent_package_name: &str,
    ) -> CargoResult<PackageId> {
        let dependent_package = self.find_contained_package(dependent_package_name)?;

        for direct_dep in self.pkg_deps[&dependent_package].keys() {
            if direct_dep.name().as_str() == dependency_name {
                return Ok(*direct_dep);
            }
        }

        for (pkg_id, pkg) in &self.pkgs {
            if pkg.name().as_str() == dependency_name {
                return Ok(*pkg_id);
            }
        }

        Err(anyhow!(
            "Direct dependency {} not found for package {}",
            dependency_name,
            dependent_package_name
        ))
    }

    /// Resolve compatible and latest status from the corresponding
    /// `ElaborateWorkspace`s
    pub fn resolve_status(
        &self,
        compat: &ElaborateWorkspace<'_>,
        latest: &ElaborateWorkspace<'_>,
        options: &Options,
        _context: &GlobalContext,
        root: PackageId,
        skip: &HashSet<String>,
    ) -> CargoResult<Vec<StatusEntry>> {
        struct QueueEntry {
            #[cfg(feature = "debug")]
            path: Vec<PackageId>,
            parent: Option<PackageId>,
            depth: i32,
            pkg: PackageId,
            compat_pkg: Option<PackageId>,
            latest_pkg: Option<PackageId>,
        }

        let (compat_root, latest_root) = if self.workspace_mode {
            (compat.find_member(root)?, latest.find_member(root)?)
        } else {
            (
                compat.determine_root(options)?,
                latest.determine_root(options)?,
            )
        };

        let mut entries = Vec::new();
        let mut seen = FxHashSet::default();
        let mut queue = VecDeque::from([QueueEntry {
            #[cfg(feature = "debug")]
            path: vec![root],
            parent: None,
            depth: 0,
            pkg: root,
            compat_pkg: Some(compat_root),
            latest_pkg: Some(latest_root),
        }]);
        while let Some(QueueEntry {
            #[cfg(feature = "debug")]
            path,
            parent,
            depth,
            pkg,
            compat_pkg,
            latest_pkg,
        }) = queue.pop_front()
        {
            if options
                .ignore
                .iter()
                .any(|name| name == pkg.name().as_str())
            {
                continue;
            }
            // generate pkg_status
            let status = PkgStatus {
                compat: Status::from_versions(pkg.version(), compat_pkg.map(PackageId::version)),
                latest: Status::from_versions(pkg.version(), latest_pkg.map(PackageId::version)),
            };
            debug!(
                _context,
                "STATUS => PKG: {}; PATH: {:?}; COMPAT: {:?}; LATEST: {:?}; STATUS: {:?}",
                pkg,
                path,
                compat_pkg,
                latest_pkg,
                status
            );
            entries.push(StatusEntry {
                parent,
                package: pkg,
                depth,
                status,
            });
            // We don't need to re-queue the same package / compat / latest trio
            // that we've previously processed; we'll just repeat the same work
            // (e.g. if we find the same subtree at a different depth in the
            // graph).
            if !seen.insert((pkg, compat_pkg, latest_pkg)) {
                continue;
            }
            if options.depth.is_none_or(|max| depth < max) {
                self.report_dependencies(pkg, options)
                    .filter(|&dep| !skip.contains(dep.name().as_str()))
                    .filter(|&dep| {
                        !self.workspace_mode
                            || !self
                                .workspace
                                .members()
                                .any(|member| member.package_id() == dep)
                    })
                    .for_each(|dep| {
                        let name = dep.name();
                        let compat_pkg = compat_pkg.and_then(|id| {
                            compat
                                .report_dependencies(id, options)
                                .find(|dep| dep.name() == name)
                        });
                        let latest_pkg = latest_pkg.and_then(|id| {
                            latest
                                .report_dependencies(id, options)
                                .find(|dep| dep.name() == name)
                        });
                        queue.push_back(QueueEntry {
                            #[cfg(feature = "debug")]
                            path: {
                                let mut path = path.clone();
                                path.push(dep);
                                path
                            },
                            parent: Some(pkg),
                            depth: depth + 1,
                            pkg: dep,
                            compat_pkg,
                            latest_pkg,
                        });
                    });
            }
        }

        Ok(entries)
    }

    fn collect_dependency_lines(
        &self,
        options: &Options,
        entries: &[StatusEntry],
    ) -> CargoResult<(BTreeSet<String>, BTreeSet<String>)> {
        let mut workspace_lines = BTreeSet::new();
        let mut package_lines = BTreeSet::new();
        for entry in entries {
            let pkg = entry.package;
            let name = pkg.name().to_string();
            let status = &entry.status;

            if (status.compat.is_changed() || status.latest.is_changed())
                && (options.packages.is_empty() || options.packages.contains(&name))
            {
                if let Some(parent) = entry.parent {
                    let dependency = &self.pkg_deps[&parent][&pkg];
                    let label = if self.workspace_mode
                        || parent == self.workspace.current()?.package_id()
                    {
                        name.clone()
                    } else {
                        format!("{}->{}", self.pkgs[&parent].name(), name)
                    };
                    let line = format!(
                        "{}\t{}\t{}\t{}\t{:?}\t{}\n",
                        label,
                        pkg.version(),
                        status.compat,
                        status.latest,
                        dependency.kind(),
                        dependency
                            .platform()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "---".to_owned())
                    );

                    if entry.depth == 1 && self.workspace_deps.contains(&name) {
                        workspace_lines.insert(line);
                    } else {
                        package_lines.insert(line);
                    }
                } else {
                    let line = format!(
                        "{}\t{}\t{}\t{}\t---\t---\n",
                        name,
                        pkg.version(),
                        status.compat,
                        status.latest
                    );
                    package_lines.insert(line);
                }
            }
        }

        Ok((workspace_lines, package_lines))
    }

    pub fn print_list(&self, options: &Options, entries: &[StatusEntry]) -> CargoResult<i32> {
        let (workspace_lines, mut package_lines) =
            self.collect_dependency_lines(options, entries)?;
        package_lines.extend(workspace_lines);

        if package_lines.is_empty() {
            println!("All dependencies are up to date, yay!");
        }
        Self::print_dependency_table(None, false, &package_lines)
    }

    pub fn print_workspace_list(
        &self,
        compat: &ElaborateWorkspace<'_>,
        latest: &ElaborateWorkspace<'_>,
        options: &Options,
        context: &GlobalContext,
        skip: &HashSet<String>,
    ) -> CargoResult<i32> {
        let mut workspace_lines = BTreeSet::new();
        let mut member_tables = Vec::new();
        for member in self.workspace.members() {
            let entries =
                self.resolve_status(compat, latest, options, context, member.package_id(), skip)?;
            let (ws_lines, package_lines) = self.collect_dependency_lines(options, &entries)?;
            workspace_lines.extend(ws_lines);
            if !package_lines.is_empty() {
                member_tables.push((member.name(), package_lines));
            }
        }

        let mut count = Self::print_dependency_table(Some("Workspace"), false, &workspace_lines)?;
        for (name, lines) in member_tables {
            count += Self::print_dependency_table(Some(name.as_str()), count > 0, &lines)?;
        }
        if count == 0 {
            println!("All dependencies are up to date, yay!");
        }
        Ok(count)
    }

    fn print_dependency_table(
        heading: Option<&str>,
        preceding_line: bool,
        lines: &BTreeSet<String>,
    ) -> CargoResult<i32> {
        if lines.is_empty() {
            return Ok(0);
        }
        if preceding_line {
            println!();
        }
        if let Some(heading) = heading {
            println!("{heading}\n================");
        }

        let mut tw = TabWriter::new(vec![]);
        writeln!(&mut tw, "Name\tProject\tCompat\tLatest\tKind\tPlatform")?;
        writeln!(&mut tw, "----\t-------\t------\t------\t----\t--------")?;

        for line in lines {
            write!(&mut tw, "{line}")?;
        }

        tw.flush()?;
        write!(io::stdout(), "{}", String::from_utf8(tw.into_inner()?)?)?;
        io::stdout().flush()?;

        Ok(lines.len() as i32)
    }

    pub fn print_json(
        &self,
        options: &Options,
        root: PackageId,
        entries: &[StatusEntry],
    ) -> CargoResult<i32> {
        let mut crate_graph = CrateMetadata {
            crate_name: root.name().to_string(),
            workspace_dependencies: BTreeSet::new(),
            dependencies: BTreeSet::new(),
        };

        for entry in entries {
            let pkg = entry.package;
            let name = pkg.name().to_string();

            // generate lines
            let status = &entry.status;
            if (status.compat.is_changed() || status.latest.is_changed())
                && (options.packages.is_empty() || options.packages.contains(&name))
            {
                let line = if let Some(parent) = entry.parent {
                    let dependency = &self.pkg_deps[&parent][&pkg];
                    let label = if self.workspace_mode
                        || parent == self.workspace.current()?.package_id()
                    {
                        name.clone()
                    } else {
                        format!("{}->{}", self.pkgs[&parent].name(), name)
                    };

                    let dependency_type = match dependency.kind() {
                        DepKind::Normal => "Normal",
                        DepKind::Development => "Development",
                        DepKind::Build => "Build",
                    };

                    Metadata {
                        name: label,
                        project: pkg.version().to_string(),
                        compat: status.compat.to_string(),
                        latest: status.latest.to_string(),
                        kind: Some(dependency_type.to_string()),
                        platform: dependency.platform().map(|p| p.to_string()),
                    }
                } else {
                    Metadata {
                        name: name.clone(),
                        project: pkg.version().to_string(),
                        compat: status.compat.to_string(),
                        latest: status.latest.to_string(),
                        kind: None,
                        platform: None,
                    }
                };

                if entry.depth == 1 && self.workspace_deps.contains(&name) {
                    crate_graph.workspace_dependencies.insert(line);
                } else {
                    crate_graph.dependencies.insert(line);
                }
            }
        }

        println!("{}", serde_json::to_string(&crate_graph)?);

        Ok((crate_graph.workspace_dependencies.len() + crate_graph.dependencies.len()) as i32)
    }
}
