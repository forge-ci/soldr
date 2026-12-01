use std::io;

use url::Url;

/// Render a containerd hosts.toml with the Soldr mirror first and the registry
/// itself as the fallback server.
pub fn containerd_hosts_toml(mirror: &str, registry: &str) -> io::Result<String> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
    if registry == super::HUB || super::registry(registry) != Some(registry) {
        return Err(invalid("unsupported non-Hub OCI registry"));
    }

    let url = Url::parse(mirror).map_err(|_| invalid("invalid OCI mirror URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid("OCI mirror URL must be an HTTP(S) origin"));
    }

    Ok(format!(
        "server = \"https://{registry}\"\n\n[host.\"{}/oci/{registry}/v2\"]\n  capabilities = [\"pull\", \"resolve\"]\n  override_path = true\n",
        url.origin().ascii_serialization(),
    ))
}

#[cfg(test)]
mod tests {
    use super::containerd_hosts_toml;

    #[test]
    fn oci_containerd_hosts_configures_mirror_and_upstream_fallback() {
        for registry in ["ghcr.io", "quay.io", "mcr.microsoft.com", "public.ecr.aws"] {
            let rendered = containerd_hosts_toml("http://127.0.0.1:3128/", registry).unwrap();
            let config: toml::Value = toml::from_str(&rendered).unwrap();
            let upstream = format!("https://{registry}");
            assert_eq!(config["server"].as_str(), Some(upstream.as_str()));
            let hosts = config["host"].as_table().unwrap();
            assert_eq!(hosts.len(), 1);
            let mirror = &hosts[&format!("http://127.0.0.1:3128/oci/{registry}/v2")];
            assert_eq!(mirror["override_path"].as_bool(), Some(true));
            let capabilities = mirror["capabilities"].as_array().unwrap();
            assert_eq!(
                capabilities,
                &[toml::Value::from("pull"), toml::Value::from("resolve")]
            );
        }
    }

    #[test]
    fn oci_containerd_hosts_rejects_unsupported_origins_and_registries() {
        for mirror in [
            "file:///tmp/mirror",
            "http://user:pass@mirror:3128",
            "http://mirror:3128/subpath",
            "http://mirror:3128/?query",
            "http://mirror:3128/#fragment",
        ] {
            assert!(containerd_hosts_toml(mirror, "ghcr.io").is_err());
        }
        assert!(containerd_hosts_toml("http://mirror:3128", "private.example").is_err());
    }
}
