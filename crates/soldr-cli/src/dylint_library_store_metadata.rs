//! Resolve only lint-library dependency subgraphs, including standalone lint workspaces.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    resolve: Resolve,
}
#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    version: String,
    source: Option<String>,
    manifest_path: PathBuf,
}
#[derive(Deserialize)]
struct Resolve {
    nodes: Vec<Node>,
}
#[derive(Deserialize)]
struct Node {
    id: String,
    dependencies: Vec<String>,
    #[serde(default)]
    features: Vec<String>,
}

fn load(cargo: &Path, root: &Path) -> Result<Metadata, Box<dyn std::error::Error>> {
    let rustc_sibling = cargo
        .parent()
        .map(|p| p.join(crate::platform::executable::name::native("rustc")))
        .filter(|p| p.is_file());
    let mut command =
        crate::core::tools::cargo::Cargo::with_options(crate::core::tools::cargo::CargoOptions {
            executable: crate::core::tools::cargo::CargoExecutable::Path(cargo),
            working_dir: Some(root),
            rustc_override: rustc_sibling.as_deref(),
            ..crate::core::tools::cargo::CargoOptions::default()
        })
        .render_request(crate::core::tools::cargo::CargoRequest::Metadata(
            crate::core::tools::cargo::MetadataRequest::default(),
        ));
    crate::toolchain_dir_name::carry_toolchain_into_probe(&mut command, root);
    let output = crate::core::command_output_with_timeout(&mut command, "dylint store metadata")?;
    if !output.status.success() {
        return Err(format!(
            "Dylint store metadata for {}: {}",
            root.display(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

pub(super) fn dependency_closure(
    root: &Path,
    libraries: &[PathBuf],
) -> Result<String, Box<dyn std::error::Error>> {
    let root = root.canonicalize()?;
    let cargo = crate::binaries::resolve_toolchain_binary("cargo")?;
    // A virtual workspace may contain only excluded, standalone lint libraries.
    // Cargo cannot describe an empty workspace; each library still has a graph.
    let workspace = load(&cargo, &root).ok();
    let mut workspace_packages = BTreeMap::new();
    for package in workspace.iter().flat_map(|metadata| &metadata.packages) {
        if let Ok(path) = package.manifest_path.canonicalize() {
            workspace_packages.entry(path).or_insert(package);
        }
    }
    let mut records = BTreeSet::new();
    for library in libraries {
        let manifest = library.join("Cargo.toml").canonicalize()?;
        // Excluded Dylint libraries commonly declare their own [workspace].
        if let Some((workspace, package)) =
            workspace.as_ref().zip(workspace_packages.get(&manifest))
        {
            collect(workspace, &package.id, &mut records)?;
            continue;
        }
        let metadata = load(&cargo, library)?;
        let package = metadata
            .packages
            .iter()
            .find(|package| {
                package
                    .manifest_path
                    .canonicalize()
                    .is_ok_and(|path| path == manifest)
            })
            .ok_or("declared Dylint library missing from cargo metadata")?;
        collect(&metadata, &package.id, &mut records)?;
    }
    Ok(records.into_iter().collect::<Vec<_>>().join("\n"))
}

fn collect(
    metadata: &Metadata,
    start: &str,
    records: &mut BTreeSet<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let nodes: BTreeMap<_, _> = metadata
        .resolve
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let packages: BTreeMap<_, _> = metadata
        .packages
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let mut pending = vec![start];
    let mut visited = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !visited.insert(id) {
            continue;
        }
        let package = packages.get(id).ok_or("missing resolved package")?;
        // Cargo's path IDs are file URLs (escaped spaces, platform-dependent
        // drive syntax). A path package is identified by its name and version
        // alone: the same crate materialises at a different depth in a subtree
        // checkout (`sub/lint-dep` instead of `lint-dep`), and keying on that
        // prefix made one lint set rebuild a whole store tree per layout. Cargo
        // forbids two members sharing a name, so name+version is unambiguous.
        let id = if package.source.is_none() {
            format!("path#{}@{}", package.name, package.version)
        } else {
            package.id.clone()
        };
        let node = nodes
            .get(package.id.as_str())
            .ok_or("missing resolve node")?;
        let mut features = node.features.clone();
        features.sort();
        features.dedup();
        records.insert(serde_json::to_string(&(
            id,
            &package.name,
            &package.version,
            &package.source,
            features,
        ))?);
        pending.extend(node.dependencies.iter().map(String::as_str));
    }
    Ok(())
}
