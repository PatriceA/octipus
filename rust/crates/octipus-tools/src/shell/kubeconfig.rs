//! Operator-approved kubeconfigs for shell commands
//! (src/security/cli-kubeconfig.ts): `security.cliKubeconfigs` entries,
//! checked unchanged on every use and handed to a personal host run as
//! `KUBECONFIG` with the file mounted read-only.

use yaml_rust2::{Yaml, YamlLoader};

use crate::ToolContext;
use crate::environment::{Backend, Env, set_all};

/// One `security.cliKubeconfigs` entry (`CliKubeconfig`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliKubeconfig {
    pub user_id: String,
    pub path: String,
    pub resolved_path: String,
    pub context: String,
}

/// `inspectCliKubeconfig`'s refusal for anything but an absolute path.
const NOT_ABSOLUTE: &str = "Choose an absolute kubeconfig file path on the Octipus server.";
/// `inspectCliKubeconfig`'s refusal for an unreadable or incomplete file.
const UNUSABLE: &str = "Kubeconfig must be a readable file (at most 1 MiB), with a complete current context and embedded credentials/certificate data. External credential files are not mounted.";
/// `withCliKubeconfig`'s refusal when the approved file changed.
pub const CHANGED: &str =
    "Approved kubeconfig changed. Open Settings → CLI tools and select it again.";

/// `inspectCliKubeconfig(path)`: `(resolvedPath, context)`.
///
/// # Errors
/// Node's two refusal messages.
pub fn inspect_cli_kubeconfig(path: &str) -> Result<(String, String), String> {
    if !path.starts_with('/') || path.chars().any(|c| u32::from(c) < 0x20) {
        return Err(NOT_ABSOLUTE.into());
    }
    inspect(path).ok_or_else(|| UNUSABLE.into())
}

fn inspect(path: &str) -> Option<(String, String)> {
    let resolved = std::fs::canonicalize(path).ok()?;
    let meta = std::fs::metadata(&resolved).ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let text = std::fs::read_to_string(&resolved).ok()?;
    if !crate::yaml::fits(&text) {
        return None;
    }
    let doc = YamlLoader::load_from_str(&text).ok()?.into_iter().next()?;
    let context = doc["current-context"].as_str()?.to_owned();
    let named = |list: &str, name: &Yaml, field: &str| -> Option<Yaml> {
        let name = name.as_str()?;
        doc[list]
            .as_vec()?
            .iter()
            .find(|e| e["name"].as_str() == Some(name))
            .map(|e| e[field].clone())
            .filter(|v| !v.is_badvalue())
    };
    let selected = named("contexts", &Yaml::String(context.clone()), "context")?;
    let cluster = named("clusters", &selected["cluster"], "cluster")?;
    let user = named("users", &selected["user"], "user")?;
    if !truthy(&cluster) || !truthy(&user) || cluster["server"].as_str().is_none() {
        return None;
    }
    // Exposing a kubeconfig must not silently expose adjacent private key files.
    if truthy(&cluster["certificate-authority"])
        || truthy(&user["client-certificate"])
        || truthy(&user["client-key"])
        || truthy(&user["tokenFile"])
    {
        return None;
    }
    Some((resolved.to_string_lossy().into_owned(), context))
}

/// A truthy JS value of a YAML node (`!!v` after js-yaml's load).
fn truthy(v: &Yaml) -> bool {
    match v {
        Yaml::Null | Yaml::BadValue | Yaml::Boolean(false) => false,
        Yaml::String(s) => !s.is_empty(),
        Yaml::Integer(i) => *i != 0,
        Yaml::Real(r) => r.parse::<f64>().is_ok_and(|f| f != 0.0 && !f.is_nan()),
        _ => true,
    }
}

/// `withCliKubeconfig(caller, options)`: the user's approved kubeconfig as
/// `KUBECONFIG` plus its read-only mount, for a personal run on this host
/// only. A space, a remote trigger, a federated audience, another user or a
/// selected environment that is not the host's own identity gets nothing.
///
/// # Errors
/// [`CHANGED`] when the approved file moved or changed its context, or
/// [`inspect_cli_kubeconfig`]'s refusal when it is no longer usable.
pub fn with_cli_kubeconfig(
    approved: &[CliKubeconfig],
    ctx: &ToolContext,
    env: &mut Env,
    extra_read_only: &mut Vec<String>,
) -> Result<(), String> {
    if ctx.user_id.is_empty() || ctx.in_space || ctx.remote_trigger || ctx.audience_federated {
        return Ok(());
    }
    if let Some(environment) = &ctx.environment
        && (environment.backend != Backend::Host || !environment.host_identity)
    {
        return Ok(());
    }
    let Some(entry) = approved.iter().find(|e| e.user_id == ctx.user_id) else {
        return Ok(());
    };
    let (resolved, context) = inspect_cli_kubeconfig(&entry.path)?;
    if resolved != entry.resolved_path || context != entry.context {
        return Err(CHANGED.into());
    }
    set_all(env, [("KUBECONFIG".to_owned(), resolved.clone())]);
    extra_read_only.push(resolved);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "current-context: dev\ncontexts:\n- name: dev\n  context: {cluster: c, user: u}\nclusters:\n- name: c\n  cluster: {server: 'https://k8s.example:6443', certificate-authority-data: QUJD}\nusers:\n- name: u\n  user: {token: abc}\n";

    fn approved(dir: &std::path::Path, body: &str) -> CliKubeconfig {
        let path = dir.join("config");
        std::fs::write(&path, body).unwrap();
        let (resolved_path, context) =
            inspect_cli_kubeconfig(path.to_str().unwrap()).expect("usable kubeconfig");
        CliKubeconfig {
            user_id: "u1".into(),
            path: path.to_string_lossy().into_owned(),
            resolved_path,
            context,
        }
    }

    #[test]
    fn inspection_follows_node_refusals() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(inspect_cli_kubeconfig("config").unwrap_err(), NOT_ABSOLUTE);
        assert_eq!(
            inspect_cli_kubeconfig("/a\u{1}b").unwrap_err(),
            NOT_ABSOLUTE
        );
        let entry = approved(dir.path(), GOOD);
        assert_eq!(entry.context, "dev");
        for bad in [
            GOOD.replace("current-context: dev", "current-context: other"),
            GOOD.replace("server: 'https://k8s.example:6443', ", ""),
            GOOD.replace("{token: abc}", "{client-key: /home/k.pem}"),
            GOOD.replace(
                "certificate-authority-data: QUJD",
                "certificate-authority: /ca.pem",
            ),
            GOOD.replace("{token: abc}", "{tokenFile: /t}"),
            "- not a map".to_owned(),
        ] {
            let path = dir.path().join("bad");
            std::fs::write(&path, &bad).unwrap();
            assert_eq!(
                inspect_cli_kubeconfig(path.to_str().unwrap()).unwrap_err(),
                UNUSABLE,
                "{bad}"
            );
        }
        assert_eq!(
            inspect_cli_kubeconfig(dir.path().to_str().unwrap()).unwrap_err(),
            UNUSABLE
        );
    }

    #[test]
    fn inspection_size_limit_is_inclusive_and_invalid_utf8_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        let file = path.to_str().unwrap();
        let mut body = GOOD.to_owned();
        body.push('#');
        body.push_str(&"x".repeat(1024 * 1024 - body.len()));
        assert_eq!(body.len(), 1024 * 1024);
        std::fs::write(&path, &body).unwrap();
        assert_eq!(inspect_cli_kubeconfig(file).unwrap().1, "dev");

        body.push('x');
        std::fs::write(&path, &body).unwrap();
        assert_eq!(inspect_cli_kubeconfig(file).unwrap_err(), UNUSABLE);
        for bytes in [&b""[..], &[0xff, 0xfe][..]] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(inspect_cli_kubeconfig(file).unwrap_err(), UNUSABLE);
        }
    }

    #[test]
    fn approved_symlink_retargeting_is_refused_without_mutating_run_options() {
        let dir = tempfile::tempdir().unwrap();
        let original = approved(dir.path(), GOOD);
        let alternate = dir.path().join("alternate");
        std::fs::write(&alternate, GOOD).unwrap();
        let link = dir.path().join("selected");
        std::os::unix::fs::symlink(&original.path, &link).unwrap();
        let entry = CliKubeconfig {
            path: link.to_string_lossy().into_owned(),
            ..original.clone()
        };
        let ctx = ToolContext {
            user_id: "u1".into(),
            ..ToolContext::default()
        };
        let sentinel_env = vec![("KEEP".to_owned(), "value".to_owned())];
        let sentinel_mounts = vec!["/already-approved".to_owned()];
        let apply = || {
            let (mut env, mut mounts) = (sentinel_env.clone(), sentinel_mounts.clone());
            let result =
                with_cli_kubeconfig(std::slice::from_ref(&entry), &ctx, &mut env, &mut mounts);
            (result, env, mounts)
        };
        let (result, env, mounts) = apply();
        result.unwrap();
        assert_eq!(
            env.last().unwrap(),
            &("KUBECONFIG".into(), original.resolved_path.clone())
        );
        assert_eq!(mounts.last().unwrap(), &original.resolved_path);

        // Same context and bytes, different resolved file: approval does not transfer.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&alternate, &link).unwrap();
        let (result, env, mounts) = apply();
        assert_eq!(result.unwrap_err(), CHANGED);
        assert_eq!(env, sentinel_env);
        assert_eq!(mounts, sentinel_mounts);

        std::fs::remove_file(&alternate).unwrap();
        let (result, env, mounts) = apply();
        assert_eq!(result.unwrap_err(), UNUSABLE);
        assert_eq!(env, sentinel_env);
        assert_eq!(mounts, sentinel_mounts);

        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&original.path, &link).unwrap();
        apply().0.unwrap();
    }

    #[test]
    fn only_a_personal_host_run_of_the_approved_user_gets_it() {
        let dir = tempfile::tempdir().unwrap();
        let entry = approved(dir.path(), GOOD);
        let list = [entry.clone()];
        let run = |ctx: &ToolContext| {
            let (mut env, mut ro) = (Env::new(), Vec::new());
            with_cli_kubeconfig(&list, ctx, &mut env, &mut ro).map(|()| (env, ro))
        };
        let owner = ToolContext {
            user_id: "u1".into(),
            ..ToolContext::default()
        };
        let (env, ro) = run(&owner).unwrap();
        assert_eq!(
            env,
            [("KUBECONFIG".to_owned(), entry.resolved_path.clone())]
        );
        assert_eq!(ro, std::slice::from_ref(&entry.resolved_path));
        for ctx in [
            ToolContext {
                user_id: "u2".into(),
                ..ToolContext::default()
            },
            ToolContext::default(),
            ToolContext {
                in_space: true,
                ..owner.clone()
            },
            ToolContext {
                remote_trigger: true,
                ..owner.clone()
            },
            ToolContext {
                audience_federated: true,
                ..owner.clone()
            },
        ] {
            assert_eq!(run(&ctx).unwrap(), (Env::new(), Vec::new()));
        }
        // A changed context after approval is refused, not silently used.
        std::fs::write(&entry.path, GOOD.replace("dev", "prod")).unwrap();
        assert_eq!(run(&owner).unwrap_err(), CHANGED);
    }
}
