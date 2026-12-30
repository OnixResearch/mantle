//! Deterministic, properly-escaped Nickel renderer for `mantle.home-manifest.v1`.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::schema::CredentialProvider;
use crate::schema::CredentialSpec;
use crate::schema::FileOwnershipMode;
use crate::schema::HomeFileSpec;
use crate::schema::HomeManifest;
use crate::schema::PackageSpec;

/// Render a `HomeManifest` into clean, deterministic Nickel source (`mantle.home-manifest.v1`)
/// that round-trips identically through `mantle eval` and `HomeManifest::parse_json`.
pub fn render_manifest_nickel(manifest: &HomeManifest) -> String {
    let mut out = String::with_capacity(1024);
    out.push_str("{\n");
    push_str_field(&mut out, "  ", "schema", &manifest.schema);
    out.push_str(&format!("  version = {},\n", manifest.version));
    push_str_field(&mut out, "  ", "user", &manifest.user);
    if let Some(home_dir) = &manifest.home_dir {
        push_str_field(&mut out, "  ", "home_dir", home_dir);
    }
    render_packages(&mut out, &manifest.packages);
    render_files(&mut out, &manifest.files);
    render_user_units(&mut out, &manifest.user_units);
    if !manifest.enabled_user_units.is_empty() {
        render_enabled_user_units(&mut out, &manifest.enabled_user_units);
    }
    render_credentials(&mut out, &manifest.credentials);
    if let Some(preflight) = &manifest.preflight_workflow {
        push_str_field(&mut out, "  ", "preflight_workflow", preflight);
    }
    render_reload_hooks(&mut out, &manifest.reload_hooks);
    out.push_str("}\n");
    out
}

fn render_packages(out: &mut String, packages: &[PackageSpec]) {
    if packages.is_empty() {
        out.push_str("  packages = [],\n");
        return;
    }
    out.push_str("  packages = [\n");
    for package in packages {
        match package {
            PackageSpec::StorePath(path) => {
                out.push_str("    ");
                push_nickel_string(out, path);
                out.push_str(",\n");
            }
            PackageSpec::Named(named) => {
                out.push_str("    { name = ");
                push_nickel_string(out, &named.name);
                out.push_str(", store_path = ");
                push_nickel_string(out, &named.store_path);
                out.push_str(" },\n");
            }
        }
    }
    out.push_str("  ],\n");
}

fn render_files(out: &mut String, files: &BTreeMap<String, HomeFileSpec>) {
    if files.is_empty() {
        out.push_str("  files = {},\n");
        return;
    }
    out.push_str("  files = {\n");
    for (path, spec) in files {
        out.push_str("    ");
        push_nickel_string(out, path);
        out.push_str(" = {\n");
        push_str_field(out, "      ", "mode", ownership_mode_str(spec.mode));
        if let Some(source_path) = &spec.source_path {
            push_str_field(out, "      ", "source_path", source_path);
        }
        if let Some(content) = &spec.content {
            push_str_field(out, "      ", "content", content);
        }
        if let Some(perms) = spec.permissions {
            let octal = perms.to_octal_string();
            push_str_field(out, "      ", "permissions", &octal);
        }
        if let Some(hook) = &spec.reload_hook {
            push_str_field(out, "      ", "reload_hook", hook);
        }
        if let Some(digest) = &spec.blake3 {
            push_str_field(out, "      ", "blake3", digest);
        }
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
}

fn render_user_units(out: &mut String, user_units: &BTreeMap<String, String>) {
    if user_units.is_empty() {
        out.push_str("  user_units = {},\n");
        return;
    }
    out.push_str("  user_units = {\n");
    for (unit_name, body) in user_units {
        out.push_str("    ");
        push_nickel_string(out, unit_name);
        out.push_str(" = ");
        push_nickel_string(out, body);
        out.push_str(",\n");
    }
    out.push_str("  },\n");
}

fn render_enabled_user_units(out: &mut String, enabled: &BTreeMap<String, Vec<String>>) {
    out.push_str("  enabled_user_units = {\n");
    for (unit_name, targets) in enabled {
        out.push_str("    ");
        push_nickel_string(out, unit_name);
        out.push_str(" = [");
        for (idx, target) in targets.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            push_nickel_string(out, target);
        }
        out.push_str("],\n");
    }
    out.push_str("  },\n");
}

fn render_credentials(out: &mut String, credentials: &BTreeMap<String, CredentialSpec>) {
    if credentials.is_empty() {
        out.push_str("  credentials = {},\n");
        return;
    }
    out.push_str("  credentials = {\n");
    for (name, cred) in credentials {
        out.push_str("    ");
        push_nickel_string(out, name);
        out.push_str(" = {\n");
        push_str_field(out, "      ", "provider", credential_provider_str(cred.provider));
        push_str_field(out, "      ", "unit", &cred.unit);
        push_str_field(out, "      ", "scope", &cred.scope);
        push_str_field(out, "      ", "artifact", &cred.artifact);
        push_str_field(out, "      ", "file", &cred.file);
        if let Some(rel) = &cred.runtime_rel_path {
            push_str_field(out, "      ", "runtime_rel_path", rel);
        }
        out.push_str("    },\n");
    }
    out.push_str("  },\n");
}

fn render_reload_hooks(out: &mut String, hooks: &BTreeMap<String, Vec<String>>) {
    if hooks.is_empty() {
        out.push_str("  reload_hooks = {},\n");
        return;
    }
    out.push_str("  reload_hooks = {\n");
    for (name, argv) in hooks {
        out.push_str("    ");
        push_nickel_string(out, name);
        out.push_str(" = [");
        for (idx, arg) in argv.iter().enumerate() {
            if idx > 0 {
                out.push_str(", ");
            }
            push_nickel_string(out, arg);
        }
        out.push_str("],\n");
    }
    out.push_str("  },\n");
}

fn push_str_field(out: &mut String, indent: &str, key: &str, value: &str) {
    out.push_str(indent);
    out.push_str(key);
    out.push_str(" = ");
    push_nickel_string(out, value);
    out.push_str(",\n");
}

fn push_nickel_string(out: &mut String, raw: &str) {
    out.push('"');
    let bytes = raw.as_bytes();
    for (idx, ch) in raw.char_indices() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '%' if bytes.get(idx.saturating_add(1)) == Some(&b'{') => out.push_str("\\%"),
            c if is_ascii_control(c) => {
                let code = u32::from(c);
                out.push_str(&format!("\\x{code:02x}"));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

fn is_ascii_control(ch: char) -> bool {
    let code = u32::from(ch);
    code < 0x20 || code == 0x7f
}

const fn ownership_mode_str(mode: FileOwnershipMode) -> &'static str {
    match mode {
        FileOwnershipMode::Immutable => "immutable",
        FileOwnershipMode::Reactive => "reactive",
        FileOwnershipMode::Seeded => "seeded",
    }
}

const fn credential_provider_str(provider: CredentialProvider) -> &'static str {
    match provider {
        CredentialProvider::AspenVaultIroh => "aspen-vault-iroh",
    }
}
