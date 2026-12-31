//! kryos.toml manifest parsing and serialization.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::Path;

use crate::semver::VersionReq;

/// Top-level manifest (kryos.toml).
#[derive(Debug, Deserialize, Serialize)]
pub struct Manifest {
    pub package: PackageInfo,
    #[serde(default)]
    pub dependencies: HashMap<String, DepSpec>,
    /// `[dependencies.caps]`: the capability ceiling of each named dependency
    /// (the most authority its code may need). Read and written by
    /// [`Manifest::from_str`] / [`Manifest::to_toml`], not by serde.
    #[serde(skip)]
    pub dependency_caps: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub capabilities: CapabilitiesConfig,
    #[serde(default)]
    pub build: BuildConfig,
}

/// Remove `[dependencies.caps]` from a parsed kryos.toml and return it. A
/// `caps` entry with a `path` or `git` key is a dependency named `caps` and
/// stays. Every ceiling must be a list of strings.
fn take_dependency_caps(v: &mut toml::Value) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out = BTreeMap::new();
    let Some(deps) = v.get_mut("dependencies").and_then(|d| d.as_table_mut()) else {
        return Ok(out);
    };
    let is_ceiling_table = deps
        .get("caps")
        .and_then(|c| c.as_table())
        .is_some_and(|t| !t.contains_key("path") && !t.contains_key("git"));
    if !is_ceiling_table {
        return Ok(out);
    }
    let Some(toml::Value::Table(t)) = deps.remove("caps") else { return Ok(out) };
    for (name, val) in t {
        let bad = || format!("kryos.toml: `[dependencies.caps]` entry `{name}` must be a list of capability names, like `{name} = [\"net:http\"]`");
        let list = val.as_array().ok_or_else(bad)?;
        let caps = list
            .iter()
            .map(|c| c.as_str().map(str::to_string).ok_or_else(bad))
            .collect::<Result<Vec<String>, String>>()?;
        out.insert(name, caps);
    }
    Ok(out)
}

/// `[package]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    #[serde(default = "default_edition")]
    pub edition: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub license: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
}

fn default_edition() -> String {
    "2026".to_string()
}

/// A dependency specification - either a simple string or an inline table.
///
/// Simple string form: `"github:kryos-lang/serde@^1.0.0"`
/// Table form: `{ path = "../local-lib" }` or `{ git = "...", version = "^1.0.0" }`
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DepSpec {
    /// Remote dependency: `github:org/repo@version-req`
    Remote {
        source: String,
        version_req: VersionReq,
    },
    /// Path dependency: `{ path = "../local-lib" }`
    Path { path: String },
}

impl fmt::Display for DepSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DepSpec::Remote {
                source,
                version_req,
            } => write!(f, "{source}@{version_req}"),
            DepSpec::Path { path } => write!(f, "path:{path}"),
        }
    }
}

impl Serialize for DepSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            DepSpec::Remote {
                source,
                version_req,
            } => {
                // A bare registry name is carried by the TOML KEY, so the value
                // is just the version requirement (`http-router = "*"`). Only a
                // real source URL (`github:org/repo`, contains `:` or `/`) is
                // encoded as `source@version`. Without this, `kryos pkg add
                // http-router` wrote a redundant `http-router = "http-router@*"`.
                let s = if source.is_empty()
                    || !(source.contains(':') || source.contains('/'))
                {
                    version_req.to_string()
                } else {
                    format!("{source}@{version_req}")
                };
                serializer.serialize_str(&s)
            }
            DepSpec::Path { path } => {
                use serde::ser::SerializeMap;
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("path", path)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for DepSpec {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de;

        struct DepSpecVisitor;

        impl<'de> de::Visitor<'de> for DepSpecVisitor {
            type Value = DepSpec;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(
                    "a dependency string like \"github:org/repo@^1.0.0\" or a table with 'path'",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                parse_dep_string(value).map_err(de::Error::custom)
            }

            fn visit_map<M: de::MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut path: Option<String> = None;
                let mut git: Option<String> = None;
                let mut version: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => path = Some(map.next_value()?),
                        "git" => git = Some(map.next_value()?),
                        "version" => version = Some(map.next_value()?),
                        other => {
                            // Skip unknown keys
                            let _ = map.next_value::<toml::Value>()?;
                            return Err(de::Error::unknown_field(
                                other,
                                &["path", "git", "version"],
                            ));
                        }
                    }
                }

                if let Some(p) = path {
                    Ok(DepSpec::Path { path: p })
                } else if let Some(g) = git {
                    let vr = version.ok_or_else(|| de::Error::missing_field("version"))?;
                    let version_req: VersionReq = vr.parse().map_err(de::Error::custom)?;
                    Ok(DepSpec::Remote {
                        source: g,
                        version_req,
                    })
                } else {
                    Err(de::Error::custom(
                        "dependency table must have either 'path' or 'git' field",
                    ))
                }
            }
        }

        deserializer.deserialize_any(DepSpecVisitor)
    }
}

/// Parse a dependency string like `"github:kryos-lang/serde@^1.0.0"`,
/// `"path:../mylib"`, or a bare relative/absolute path (`./foo`, `../foo`, `/abs`).
pub fn parse_dep_string(s: &str) -> Result<DepSpec, String> {
    // Explicit path: prefix
    if let Some(rest) = s.strip_prefix("path:") {
        return Ok(DepSpec::Path {
            path: rest.to_string(),
        });
    }
    // Bare path forms
    if s.starts_with("./") || s.starts_with("../") || s.starts_with('/') {
        return Ok(DepSpec::Path {
            path: s.to_string(),
        });
    }
    if let Some(at_idx) = s.rfind('@') {
        let source = &s[..at_idx];
        let version_str = &s[at_idx + 1..];
        let version_req: VersionReq = version_str.parse()?;
        Ok(DepSpec::Remote {
            source: source.to_string(),
            version_req,
        })
    } else if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        // Bare registry name (no `@version`) - default to the wildcard
        // requirement "*" so the resolver picks the latest version.
        let version_req: VersionReq = "*".parse()?;
        Ok(DepSpec::Remote {
            source: s.to_string(),
            version_req,
        })
    } else if let Ok(version_req) = s.parse::<VersionReq>() {
        // Pure version requirement like "*", "^0.1.0", ">=1.0.0".
        // The dep name (TOML key) will serve as the registry lookup key;
        // source is left empty so install() resolves it via the registry.
        Ok(DepSpec::Remote {
            source: String::new(),
            version_req,
        })
    } else {
        Err(format!(
            "invalid dependency spec: expected 'name', 'name@version', 'path:<dir>', or './<dir>', got '{s}'"
        ))
    }
}

/// `[capabilities]` section.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CapabilitiesConfig {
    #[serde(default)]
    pub allowed: Vec<String>,
    /// Enforcement mode for this project: `"permissive"`, `"inferred"`, or
    /// `"strict"`. Absent means the compiler's built-in default. `kryos new`
    /// scaffolds `mode = "inferred"` so new projects are deny-by-default.
    #[serde(default)]
    pub mode: Option<String>,
}

/// `[build]` section.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BuildConfig {
    #[serde(default = "default_target")]
    pub target: String,
    #[serde(default = "default_optimization")]
    pub optimization: String,
    #[serde(default)]
    pub output: Option<String>,
}

impl Default for BuildConfig {
    fn default() -> Self {
        Self {
            target: default_target(),
            optimization: default_optimization(),
            output: None,
        }
    }
}

fn default_target() -> String {
    "native".to_string()
}

fn default_optimization() -> String {
    "dev".to_string()
}

impl Manifest {
    /// Parse a `kryos.toml` from a string.
    pub fn from_str(s: &str) -> Result<Self, String> {
        let mut v: toml::Value =
            toml::from_str(s).map_err(|e| format!("failed to parse kryos.toml: {e}"))?;
        let caps = take_dependency_caps(&mut v)?;
        let mut m: Manifest = v
            .try_into()
            .map_err(|e| format!("failed to parse kryos.toml: {e}"))?;
        m.dependency_caps = caps;
        Ok(m)
    }

    /// Problems with `[dependencies.caps]` that the TOML shape cannot show: a
    /// ceiling for a name `[dependencies]` does not declare (a typo would
    /// otherwise cap nothing). Capability names are checked by the compiler.
    pub fn ceiling_errors(&self) -> Vec<String> {
        self.dependency_caps
            .keys()
            .filter(|k| !self.dependencies.contains_key(*k))
            .map(|k| format!("kryos.toml: `[dependencies.caps]` names `{k}`, which `[dependencies]` does not declare"))
            .collect()
    }

    /// Read and parse a `kryos.toml` from a file path.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        Self::from_str(&content)
    }

    /// Serialize back to TOML.
    pub fn to_toml(&self) -> Result<String, String> {
        let err = |e: &dyn fmt::Display| format!("failed to serialize manifest: {e}");
        let mut v = toml::Value::try_from(self).map_err(|e| err(&e))?;
        if !self.dependency_caps.is_empty() {
            let caps: toml::value::Table = self
                .dependency_caps
                .iter()
                .map(|(k, list)| {
                    let arr = list.iter().cloned().map(toml::Value::String).collect();
                    (k.clone(), toml::Value::Array(arr))
                })
                .collect();
            if let Some(root) = v.as_table_mut() {
                let deps = root
                    .entry("dependencies")
                    .or_insert_with(|| toml::Value::Table(toml::value::Table::new()));
                if let Some(t) = deps.as_table_mut() {
                    t.insert("caps".to_string(), toml::Value::Table(caps));
                }
            }
        }
        toml::to_string_pretty(&v).map_err(|e| err(&e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_basic_manifest() {
        let toml_str = r#"
[package]
name = "my-project"
version = "1.0.0"
edition = "2026"

[dependencies]
serde = "github:kryos-lang/serde@^1.0.0"
http = "github:kryos-lang/http@~0.3.0"

[capabilities]
allowed = ["net", "io"]

[build]
target = "native"
optimization = "release"
"#;
        let manifest = Manifest::from_str(toml_str).unwrap();
        assert_eq!(manifest.package.name, "my-project");
        assert_eq!(manifest.package.version, "1.0.0");
        assert_eq!(manifest.dependencies.len(), 2);
        assert_eq!(manifest.capabilities.allowed, vec!["net", "io"]);
        assert_eq!(manifest.build.target, "native");
        assert_eq!(manifest.build.optimization, "release");
    }

    #[test]
    fn parse_manifest_with_path_dep() {
        let toml_str = r#"
[package]
name = "my-project"
version = "1.0.0"

[dependencies]
local-lib = { path = "../local-lib" }
"#;
        let manifest = Manifest::from_str(toml_str).unwrap();
        match &manifest.dependencies["local-lib"] {
            DepSpec::Path { path } => assert_eq!(path, "../local-lib"),
            other => panic!("expected Path dep, got {other:?}"),
        }
    }

    #[test]
    fn parse_minimal_manifest() {
        let toml_str = r#"
[package]
name = "tiny"
version = "0.1.0"
"#;
        let manifest = Manifest::from_str(toml_str).unwrap();
        assert_eq!(manifest.package.name, "tiny");
        assert!(manifest.dependencies.is_empty());
        assert_eq!(manifest.build.target, "native");
        assert_eq!(manifest.build.optimization, "dev");
        assert_eq!(manifest.package.edition, "2026");
        assert!(manifest.dependency_caps.is_empty());
    }

    const WITH_CAPS: &str = r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
textfmt = { path = "vendor/textfmt" }
http-router = "^1.0.0"

[dependencies.caps]
textfmt = []
http-router = ["net:http", "fs:read"]
"#;

    #[test]
    fn parse_dependency_caps_table() {
        let m = Manifest::from_str(WITH_CAPS).unwrap();
        assert_eq!(m.dependencies.len(), 2, "the caps table is not a dependency");
        assert_eq!(m.dependency_caps["textfmt"], Vec::<String>::new());
        assert_eq!(m.dependency_caps["http-router"], vec!["net:http", "fs:read"]);
        assert!(m.ceiling_errors().is_empty());
    }

    #[test]
    fn dependency_caps_survive_to_toml() {
        let m = Manifest::from_str(WITH_CAPS).unwrap();
        let back = Manifest::from_str(&m.to_toml().unwrap()).unwrap();
        assert_eq!(back.dependency_caps, m.dependency_caps);
        assert_eq!(back.dependencies.len(), 2);
    }

    #[test]
    fn dependency_named_caps_stays_a_dependency() {
        let s = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies]\ncaps = { path = \"../caps\" }\n";
        let m = Manifest::from_str(s).unwrap();
        assert!(matches!(m.dependencies.get("caps"), Some(DepSpec::Path { .. })));
        assert!(m.dependency_caps.is_empty());
        let s = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies]\ncaps = \"^1.0.0\"\n";
        let m = Manifest::from_str(s).unwrap();
        assert!(m.dependencies.contains_key("caps"));
    }

    #[test]
    fn malformed_dependency_caps_are_errors() {
        for bad in ["textfmt = \"net\"", "textfmt = [1]", "textfmt = { x = 1 }"] {
            let s = format!("[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies]\ntextfmt = {{ path = \"t\" }}\n\n[dependencies.caps]\n{bad}\n");
            assert!(Manifest::from_str(&s).is_err(), "{bad}");
        }
    }

    #[test]
    fn ceiling_for_undeclared_dependency_is_reported() {
        let s = "[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies.caps]\nleft_pad = []\n";
        let m = Manifest::from_str(s).unwrap();
        let errs = m.ceiling_errors();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("left_pad"), "{errs:?}");
    }
}
