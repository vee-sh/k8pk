//! Credential refresh for contexts whose user authenticates through an exec plugin
//! (EKS `aws eks get-token`, GKE `gke-gcloud-auth-plugin`, kubelogin, ...).
//!
//! For these contexts the kubeconfig is fine: what expired is the upstream cloud
//! session (AWS SSO, gcloud, OIDC). Re-login therefore means refreshing that
//! session, never rewriting the kubeconfig or prompting for a bearer token.

use crate::error::{K8pkError, Result};
use crate::kubeconfig::{self, KubeConfig};
use serde_yaml_ng::Value as Yaml;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Default)]
pub(crate) struct ExecSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl ExecSpec {
    fn program(&self) -> &str {
        Path::new(&self.command)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.command)
    }

    fn arg_value(&self, flag: &str) -> Option<String> {
        let eq = format!("{}=", flag);
        let mut it = self.args.iter();
        while let Some(a) = it.next() {
            if a == flag {
                return it.next().cloned();
            }
            if let Some(v) = a.strip_prefix(&eq) {
                return Some(v.to_string());
            }
        }
        None
    }

    fn env_value(&self, key: &str) -> Option<String> {
        self.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    /// A command that sees the same env the exec plugin would (kubeconfig `env:` entries).
    fn command(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        for (k, v) in &self.env {
            c.env(k, v);
        }
        c
    }
}

fn get<'a>(v: &'a Yaml, key: &str) -> Option<&'a Yaml> {
    match v {
        Yaml::Mapping(m) => m.get(Yaml::from(key)),
        _ => None,
    }
}

/// Return the exec plugin spec of the user referenced by `context`, if it uses one.
pub(crate) fn exec_spec_for_context(cfg: &KubeConfig, context: &str) -> Option<ExecSpec> {
    let ctx = cfg.find_context(context)?;
    let (_, user_name) = kubeconfig::extract_context_refs(&ctx.rest).ok()?;
    let user = cfg.find_user(&user_name)?;
    let exec = get(get(&user.rest, "user")?, "exec")?;
    let command = get(exec, "command")?.as_str()?.to_string();
    let args = match get(exec, "args") {
        Some(Yaml::Sequence(s)) => s
            .iter()
            .filter_map(|a| a.as_str().map(String::from))
            .collect(),
        _ => vec![],
    };
    let env = match get(exec, "env") {
        Some(Yaml::Sequence(s)) => s
            .iter()
            .filter_map(|e| {
                Some((
                    get(e, "name")?.as_str()?.to_string(),
                    get(e, "value")?.as_str()?.to_string(),
                ))
            })
            .collect(),
        _ => vec![],
    };
    Some(ExecSpec { command, args, env })
}

/// Refresh the upstream session behind an exec plugin. Returns Ok once the
/// cloud identity is valid again (or already was).
pub(crate) fn refresh(spec: &ExecSpec, context: &str) -> Result<()> {
    match spec.program() {
        "aws" | "aws-iam-authenticator" => refresh_aws(spec, context),
        "gke-gcloud-auth-plugin" | "gcloud" => refresh_gcloud(spec),
        _ => run_plugin_interactively(spec),
    }
}

fn status_ok(mut c: Command) -> bool {
    c.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn aws_profile(spec: &ExecSpec) -> Option<String> {
    spec.arg_value("--profile")
        .or_else(|| spec.env_value("AWS_PROFILE"))
        .or_else(|| std::env::var("AWS_PROFILE").ok().filter(|s| !s.is_empty()))
}

fn aws_cmd(spec: &ExecSpec, profile: Option<&str>, args: &[&str]) -> Command {
    let mut c = spec.command("aws");
    c.args(args);
    if let Some(p) = profile {
        c.args(["--profile", p]);
    }
    c
}

fn refresh_aws(spec: &ExecSpec, context: &str) -> Result<()> {
    let profile = aws_profile(spec);
    let p = profile.as_deref();
    let label = p.unwrap_or("default");

    if status_ok(aws_cmd(spec, p, &["sts", "get-caller-identity"])) {
        // AWS side is fine; if the cluster still says 401 it's a mapping problem.
        return Ok(());
    }

    let is_sso = ["sso_session", "sso_start_url"].iter().any(|k| {
        aws_cmd(spec, p, &["configure", "get", *k])
            .stderr(Stdio::null())
            .output()
            .map(|o| o.status.success() && !o.stdout.is_empty())
            .unwrap_or(false)
    });
    if !is_sso {
        return Err(K8pkError::LoginFailed(format!(
            "AWS credentials for profile '{label}' are invalid or expired, and it is not an SSO profile.\n  \
             Refresh them with whatever issues them (aws-vault, granted, saml2aws, aws configure), then retry."
        )));
    }

    eprintln!("AWS SSO session for profile '{label}' expired (context '{context}'). Running: aws sso login");
    let ok = aws_cmd(spec, p, &["sso", "login"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok || !status_ok(aws_cmd(spec, p, &["sts", "get-caller-identity"])) {
        return Err(K8pkError::LoginFailed(format!(
            "aws sso login for profile '{label}' did not produce valid credentials"
        )));
    }
    Ok(())
}

fn refresh_gcloud(spec: &ExecSpec) -> Result<()> {
    let mut probe = spec.command("gcloud");
    probe.args(["auth", "print-access-token"]);
    if status_ok(probe) {
        return Ok(());
    }
    eprintln!("gcloud credentials expired. Running: gcloud auth login");
    let mut c = spec.command("gcloud");
    c.args(["auth", "login"]);
    if !c.status().map(|s| s.success()).unwrap_or(false) {
        return Err(K8pkError::LoginFailed("gcloud auth login failed".into()));
    }
    Ok(())
}

/// Generic plugins (kubelogin/oidc-login, azure kubelogin, ...) refresh themselves
/// when run interactively. stdout carries the ExecCredential JSON, so discard it;
/// keep stdin/stderr so browser/device-code prompts reach the user.
fn run_plugin_interactively(spec: &ExecSpec) -> Result<()> {
    eprintln!(
        "Running credential plugin '{}' to refresh login...",
        spec.program()
    );
    let mut c = spec.command(&spec.command);
    c.args(&spec.args).stdout(Stdio::null()).env(
        "KUBERNETES_EXEC_INFO",
        r#"{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","spec":{"interactive":true}}"#,
    );
    if !c.status().map(|s| s.success()).unwrap_or(false) {
        return Err(K8pkError::LoginFailed(format!(
            "credential plugin '{}' failed",
            spec.program()
        )));
    }
    Ok(())
}

/// Explain why the API server still returns 401 after the cloud identity is valid.
pub(crate) fn still_unauthorized_hint(spec: &ExecSpec, context: &str) -> String {
    if matches!(spec.program(), "aws" | "aws-iam-authenticator") {
        let profile = aws_profile(spec);
        let arn = aws_cmd(
            spec,
            profile.as_deref(),
            &[
                "sts",
                "get-caller-identity",
                "--query",
                "Arn",
                "--output",
                "text",
            ],
        )
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        let cluster = spec
            .arg_value("--cluster-name")
            .or_else(|| spec.arg_value("-i"))
            .unwrap_or_else(|| "<cluster>".into());
        let region = spec
            .arg_value("--region")
            .map(|r| format!(" --region {r}"))
            .unwrap_or_default();
        let who = arn.map(|a| format!(" (identity: {a})")).unwrap_or_default();
        return format!(
            "AWS credentials are valid{who} but EKS still rejects them for '{context}'.\n  \
             The IAM principal is not mapped into the cluster (access entries / aws-auth),\n  \
             or the token is minted for a different role/profile than the one that has access.\n  \
             Check: aws eks list-access-entries --cluster-name {cluster}{region}"
        );
    }
    format!(
        "credential plugin '{}' succeeded but the API server still returns Unauthorized for '{context}'.\n  \
         Your identity likely has no access to this cluster.",
        spec.program()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_eks_exec_spec() {
        let yaml = r#"
apiVersion: v1
kind: Config
clusters:
- name: c
  cluster: {server: "https://ABC.gr7.us-east-1.eks.amazonaws.com"}
contexts:
- name: eks
  context: {cluster: c, user: u}
users:
- name: u
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: aws
      args: [--region, us-east-1, eks, get-token, --cluster-name, prod]
      env:
      - {name: AWS_PROFILE, value: sso-admin}
"#;
        let cfg: KubeConfig = serde_yaml_ng::from_str(yaml).unwrap();
        let spec = exec_spec_for_context(&cfg, "eks").expect("exec spec");
        assert_eq!(spec.program(), "aws");
        assert_eq!(spec.arg_value("--cluster-name").as_deref(), Some("prod"));
        assert_eq!(spec.arg_value("--region").as_deref(), Some("us-east-1"));
        assert_eq!(aws_profile(&spec).as_deref(), Some("sso-admin"));
    }

    #[test]
    fn no_exec_spec_for_token_user() {
        let yaml = r#"
contexts:
- name: ocp
  context: {cluster: c, user: u}
users:
- name: u
  user: {token: sha256~abc}
"#;
        let cfg: KubeConfig = serde_yaml_ng::from_str(yaml).unwrap();
        assert!(exec_spec_for_context(&cfg, "ocp").is_none());
    }
}
