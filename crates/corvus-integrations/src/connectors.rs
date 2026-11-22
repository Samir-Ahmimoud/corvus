//! Conectores externos gobernados (*secretless*) para GitHub y Linear.
//!
//! Todas las peticiones HTTP salientes se enrutan obligatoriamente a través de
//! [`EgressProxy`] y [`SecretVault`]. Este módulo únicamente manipula
//! *placeholders* opacos (`CORVUS_SECRET_...`) y nunca accede a los secretos
//! reales en texto claro.

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use corvus_core::{CorvusError, ExternalCommentResult, ExternalIssue, ExternalProvider, Result};
use corvus_sandbox::{EgressProxy, SecretVault};
use reqwest::header::{ACCEPT, AUTHORIZATION, USER_AGENT};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tracing::debug;

/// URL base por defecto de la API REST de GitHub.
pub const DEFAULT_GITHUB_API: &str = "https://api.github.com";

/// URL base por defecto de la API GraphQL de Linear.
pub const DEFAULT_LINEAR_API: &str = "https://api.linear.app/graphql";

const CONNECTOR_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECTOR_USER_AGENT: &str = "corvus-ade/0.4";
const MAX_ERROR_EXCERPT_CHARS: usize = 400;
const MAX_ISSUE_BODY_CHARS: usize = 12_000;
const GITHUB_EXTRA_HEADERS: &[(&str, &str)] = &[("X-GitHub-Api-Version", "2022-11-28")];

const LINEAR_LIST_ISSUES_QUERY: &str = r#"
query ListTeamIssues($team: String!, $limit: Int!) {
  issues(filter: { team: { key: { eq: $team } } }, first: $limit) {
    nodes {
      id
      identifier
      title
      description
      url
      state { name }
      creator { name }
      labels { nodes { name } }
    }
  }
}
"#;

const LINEAR_FETCH_ISSUE_QUERY: &str = r#"
query FetchIssue($id: String!) {
  issue(id: $id) {
    id
    identifier
    title
    description
    url
    state { name }
    creator { name }
    labels { nodes { name } }
  }
}
"#;

const LINEAR_POST_COMMENT_MUTATION: &str = r#"
mutation PostComment($issueId: String!, $body: String!) {
  commentCreate(input: { issueId: $issueId, body: $body }) {
    success
    comment {
      id
      url
    }
  }
}
"#;

/// Conector *secretless* para la API REST v3 de GitHub.
pub struct GitHubConnector;

impl GitHubConnector {
    /// Lista incidencias abiertas en `target` (`owner/repo`), filtrando Pull Requests.
    pub async fn list_issues(
        target: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<ExternalIssue>> {
        let (owner, repo) = parse_github_target(target)?;
        let base = resolve_api_base(api_base_url, DEFAULT_GITHUB_API)?;
        let per_page = limit.unwrap_or(20).clamp(1, 100);
        let url = format!("{base}/repos/{owner}/{repo}/issues?state=open&per_page={per_page}");

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::GET,
            None,
            GITHUB_EXTRA_HEADERS,
            vault,
        )
        .await?;

        let items = payload.as_array().ok_or_else(|| {
            CorvusError::Llm("GitHub /issues no devolvió un array JSON válido".to_string())
        })?;

        let mut issues = Vec::new();
        for item in items {
            // GitHub incluye Pull Requests en `/issues`; los excluimos si `pull_request` no es nulo.
            if item.get("pull_request").is_some_and(|v| !v.is_null()) {
                continue;
            }
            issues.push(parse_github_issue(item)?);
        }

        Ok(issues)
    }

    /// Recupera una incidencia puntual `issue_id` de GitHub (`owner/repo`).
    pub async fn fetch_issue(
        target: &str,
        issue_id: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
    ) -> Result<ExternalIssue> {
        let (owner, repo) = parse_github_target(target)?;
        let issue_num = parse_positive_issue_id(issue_id)?;
        let base = resolve_api_base(api_base_url, DEFAULT_GITHUB_API)?;
        let url = format!("{base}/repos/{owner}/{repo}/issues/{issue_num}");

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::GET,
            None,
            GITHUB_EXTRA_HEADERS,
            vault,
        )
        .await?;

        parse_github_issue(&payload)
    }

    /// Publica un comentario en la incidencia `issue_id` de GitHub (`owner/repo`).
    pub async fn post_comment(
        target: &str,
        issue_id: &str,
        body: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
    ) -> Result<ExternalCommentResult> {
        let (owner, repo) = parse_github_target(target)?;
        let issue_num = parse_positive_issue_id(issue_id)?;
        let comment_body =
            validate_non_empty(body, "El cuerpo del comentario no puede estar vacío")?;
        let base = resolve_api_base(api_base_url, DEFAULT_GITHUB_API)?;
        let url = format!("{base}/repos/{owner}/{repo}/issues/{issue_num}/comments");

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::POST,
            Some(json!({ "body": comment_body })),
            GITHUB_EXTRA_HEADERS,
            vault,
        )
        .await?;

        let comment_id = payload.get("id").and_then(value_to_string).ok_or_else(|| {
            CorvusError::Llm("Respuesta de comentario en GitHub sin campo 'id'".to_string())
        })?;
        let comment_url = payload
            .get("html_url")
            .and_then(Value::as_str)
            .or_else(|| payload.get("url").and_then(Value::as_str))
            .map(str::to_string);

        Ok(ExternalCommentResult {
            provider: ExternalProvider::GitHub,
            issue_ref: format!("{owner}/{repo}#{issue_num}"),
            comment_id,
            url: comment_url,
        })
    }
}

/// Conector *secretless* para la API GraphQL de Linear.
pub struct LinearConnector;

impl LinearConnector {
    /// Lista incidencias de un equipo Linear identificado por `team_key` (p. ej. `ENG`).
    pub async fn list_issues(
        team_key: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<ExternalIssue>> {
        let team = parse_linear_team_key(team_key)?;
        let url = resolve_api_base(api_base_url, DEFAULT_LINEAR_API)?;
        let first = limit.unwrap_or(20).clamp(1, 100);

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::POST,
            Some(json!({
                "query": LINEAR_LIST_ISSUES_QUERY,
                "variables": { "team": team, "limit": first }
            })),
            &[],
            vault,
        )
        .await?;

        check_graphql_errors(&payload)?;

        let nodes = payload
            .pointer("/data/issues/nodes")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                CorvusError::Llm("Respuesta GraphQL de Linear sin 'data.issues.nodes'".to_string())
            })?;

        nodes.iter().map(parse_linear_issue).collect()
    }

    /// Recupera una incidencia de Linear por identificador (`ENG-123` o UUID).
    pub async fn fetch_issue(
        identifier: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
    ) -> Result<ExternalIssue> {
        let id = validate_linear_id(identifier, "identificador de incidencia")?;
        let url = resolve_api_base(api_base_url, DEFAULT_LINEAR_API)?;

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::POST,
            Some(json!({
                "query": LINEAR_FETCH_ISSUE_QUERY,
                "variables": { "id": id }
            })),
            &[],
            vault,
        )
        .await?;

        check_graphql_errors(&payload)?;

        let Some(node) = payload.pointer("/data/issue").filter(|v| !v.is_null()) else {
            return Err(CorvusError::NotFound(format!(
                "Incidencia Linear '{id}' no encontrada"
            )));
        };

        parse_linear_issue(node)
    }

    /// Publica un comentario en una incidencia de Linear mediante `commentCreate`.
    pub async fn post_comment(
        issue_id: &str,
        body: &str,
        secret_name: &str,
        vault: Arc<RwLock<SecretVault>>,
        api_base_url: Option<&str>,
    ) -> Result<ExternalCommentResult> {
        let id = validate_linear_id(issue_id, "issue_id")?;
        let comment_body =
            validate_non_empty(body, "El cuerpo del comentario no puede estar vacío")?;
        let url = resolve_api_base(api_base_url, DEFAULT_LINEAR_API)?;

        let payload = send_secretless_json(
            secret_name,
            &url,
            reqwest::Method::POST,
            Some(json!({
                "query": LINEAR_POST_COMMENT_MUTATION,
                "variables": { "issueId": id, "body": comment_body }
            })),
            &[],
            vault,
        )
        .await?;

        check_graphql_errors(&payload)?;

        let create_obj = payload
            .pointer("/data/commentCreate")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                CorvusError::Llm("Respuesta GraphQL de Linear sin 'data.commentCreate'".to_string())
            })?;

        if create_obj.get("success").and_then(Value::as_bool) == Some(false) {
            return Err(CorvusError::Llm(
                "Linear rechazó la publicación del comentario (success=false)".to_string(),
            ));
        }

        let comment_id = create_obj
            .pointer("/comment/id")
            .and_then(value_to_string)
            .ok_or_else(|| {
                CorvusError::Llm("Respuesta GraphQL de Linear sin 'comment.id'".to_string())
            })?;
        let comment_url = create_obj
            .pointer("/comment/url")
            .and_then(Value::as_str)
            .map(str::to_string);

        Ok(ExternalCommentResult {
            provider: ExternalProvider::Linear,
            issue_ref: id.to_string(),
            comment_id,
            url: comment_url,
        })
    }
}

/// Despacha un listado de incidencias hacia el conector correspondiente al proveedor.
pub async fn dispatch_list_issues(
    provider: ExternalProvider,
    target: &str,
    secret_name: &str,
    vault: Arc<RwLock<SecretVault>>,
    api_base_url: Option<&str>,
    limit: Option<usize>,
) -> Result<Vec<ExternalIssue>> {
    match provider {
        ExternalProvider::GitHub => {
            GitHubConnector::list_issues(target, secret_name, vault, api_base_url, limit).await
        }
        ExternalProvider::Linear => {
            LinearConnector::list_issues(target, secret_name, vault, api_base_url, limit).await
        }
    }
}

/// Despacha la obtención de una incidencia puntual hacia el conector del proveedor.
pub async fn dispatch_fetch_issue(
    provider: ExternalProvider,
    target: &str,
    issue_id: &str,
    secret_name: &str,
    vault: Arc<RwLock<SecretVault>>,
    api_base_url: Option<&str>,
) -> Result<ExternalIssue> {
    match provider {
        ExternalProvider::GitHub => {
            GitHubConnector::fetch_issue(target, issue_id, secret_name, vault, api_base_url).await
        }
        ExternalProvider::Linear => {
            if !target.trim().is_empty() {
                parse_linear_team_key(target)?;
            }
            LinearConnector::fetch_issue(issue_id, secret_name, vault, api_base_url).await
        }
    }
}

/// Despacha la publicación de un comentario hacia el conector del proveedor.
pub async fn dispatch_post_comment(
    provider: ExternalProvider,
    target: &str,
    issue_id: &str,
    body: &str,
    secret_name: &str,
    vault: Arc<RwLock<SecretVault>>,
    api_base_url: Option<&str>,
) -> Result<ExternalCommentResult> {
    match provider {
        ExternalProvider::GitHub => {
            GitHubConnector::post_comment(target, issue_id, body, secret_name, vault, api_base_url)
                .await
        }
        ExternalProvider::Linear => {
            if !target.trim().is_empty() {
                parse_linear_team_key(target)?;
            }
            LinearConnector::post_comment(issue_id, body, secret_name, vault, api_base_url).await
        }
    }
}

/// Formatea un [`ExternalIssue`] en Markdown estructurado listo para inyectar al agente.
#[must_use]
pub fn format_issue_prompt(issue: &ExternalIssue) -> String {
    let mut out = String::new();
    let key_display = match issue.provider {
        ExternalProvider::GitHub if !issue.number_or_key.starts_with('#') => {
            format!("#{}", issue.number_or_key)
        }
        _ => issue.number_or_key.clone(),
    };

    let _ = writeln!(
        out,
        "## Incidencia Externa ({} {key_display})\n",
        issue.provider
    );
    let _ = writeln!(out, "- **Título**: {}", issue.title.trim());
    let _ = writeln!(out, "- **Estado**: {}", issue.state.trim());
    if let Some(author) = issue.author.as_deref().filter(|a| !a.trim().is_empty()) {
        let _ = writeln!(out, "- **Autor**: {}", author.trim());
    }
    if !issue.labels.is_empty() {
        let _ = writeln!(out, "- **Etiquetas**: {}", issue.labels.join(", "));
    }
    if !issue.url.trim().is_empty() {
        let _ = writeln!(out, "- **URL**: {}", issue.url.trim());
    }

    out.push_str("\n### Descripción\n");
    let body = issue.body.trim();
    if body.is_empty() {
        out.push_str("(sin descripción)\n");
    } else {
        out.push_str(&truncate_chars(body, MAX_ISSUE_BODY_CHARS));
        out.push('\n');
    }

    out
}

async fn send_secretless_json(
    secret_name: &str,
    url: &str,
    method: reqwest::Method,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
    vault: Arc<RwLock<SecretVault>>,
) -> Result<Value> {
    let secret_name = secret_name.trim();
    if secret_name.is_empty() {
        return Err(CorvusError::PolicyDenied(
            "El nombre del secreto no puede estar vacío".to_string(),
        ));
    }

    let parsed_url = reqwest::Url::parse(url)
        .map_err(|e| CorvusError::Config(format!("URL de conector inválida '{url}': {e}")))?;

    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err(CorvusError::PolicyDenied(format!(
            "Esquema '{}' no permitido para conector externo",
            parsed_url.scheme()
        )));
    }
    if !parsed_url.username().is_empty() || parsed_url.password().is_some() {
        return Err(CorvusError::PolicyDenied(
            "La URL del conector no puede contener credenciales incrustadas".to_string(),
        ));
    }

    let raw_host = parsed_url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| CorvusError::Config(format!("URL de conector sin host válido: '{url}'")))?;
    let host = raw_host.trim_matches(['[', ']']).to_string();

    // Verificamos existencia del secreto y autorización explícita para el host antes de abrir red.
    let (placeholder, authorized) = {
        let guard = vault.read().await;
        let meta = guard
            .list_metadata()
            .into_iter()
            .find(|entry| entry.name == secret_name)
            .ok_or_else(|| {
                CorvusError::PolicyDenied(format!(
                    "El secreto '{secret_name}' no existe en la bóveda secretless"
                ))
            })?;

        let host_slice = [host.clone()];
        let is_allowed = guard
            .placeholders_for_hosts(&host_slice)
            .into_iter()
            .any(|(name, _)| name == secret_name);
        (meta.placeholder, is_allowed)
    };

    if !authorized {
        return Err(CorvusError::PolicyDenied(format!(
            "El secreto '{secret_name}' no está autorizado para el host '{host}'"
        )));
    }

    debug!(host = %host, method = %method, "ejecutando petición secretless vía EgressProxy");
    let proxy = EgressProxy::start(vec![host], Arc::clone(&vault)).await?;
    let exec_result = execute_proxied_request(
        &proxy.proxy_url(),
        parsed_url,
        method,
        body,
        extra_headers,
        &placeholder,
    )
    .await;
    proxy.shutdown().await;

    let (status, raw_body) = exec_result?;
    let safe_body = redact_placeholder(&raw_body, &placeholder);

    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(CorvusError::PolicyDenied(format!(
            "Conector externo rechazó la autenticación/autorización (HTTP {status}): {}",
            truncate_chars(&safe_body, MAX_ERROR_EXCERPT_CHARS)
        )));
    }

    if !status.is_success() {
        return Err(CorvusError::Llm(format!(
            "Conector externo devolvió estado HTTP {status}: {}",
            truncate_chars(&safe_body, MAX_ERROR_EXCERPT_CHARS)
        )));
    }

    serde_json::from_str::<Value>(&safe_body)
        .map_err(|e| CorvusError::Llm(format!("Respuesta JSON inválida del conector externo: {e}")))
}

async fn execute_proxied_request(
    proxy_url: &str,
    parsed_url: reqwest::Url,
    method: reqwest::Method,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
    placeholder: &str,
) -> Result<(reqwest::StatusCode, String)> {
    let proxy_cfg = reqwest::Proxy::all(proxy_url).map_err(|e| {
        CorvusError::Ipc(format!(
            "Error configurando proxy de salida secretless: {e}"
        ))
    })?;

    let client = reqwest::Client::builder()
        .proxy(proxy_cfg)
        .timeout(CONNECTOR_TIMEOUT)
        .build()
        .map_err(|e| CorvusError::Ipc(format!("Error creando cliente HTTP del conector: {e}")))?;

    let mut req = client
        .request(method, parsed_url)
        .header(USER_AGENT, CONNECTOR_USER_AGENT)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, format!("Bearer {placeholder}"));

    for (name, value) in extra_headers {
        req = req.header(*name, *value);
    }

    if let Some(json_body) = body {
        req = req.json(&json_body);
    }

    let resp = req.send().await.map_err(|e| {
        let msg = redact_placeholder(&e.to_string(), placeholder);
        CorvusError::Llm(format!(
            "Fallo de red comunicando con conector externo: {msg}"
        ))
    })?;

    let status = resp.status();
    let raw_body = resp.text().await.map_err(|e| {
        let msg = redact_placeholder(&e.to_string(), placeholder);
        CorvusError::Llm(format!(
            "Error leyendo respuesta del conector externo: {msg}"
        ))
    })?;

    Ok((status, raw_body))
}

fn resolve_api_base(api_base_url: Option<&str>, default_url: &str) -> Result<String> {
    let raw = api_base_url
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_url);
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| CorvusError::Config(format!("URL base de API inválida '{raw}': {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(CorvusError::PolicyDenied(format!(
            "Esquema '{}' no permitido en api_base_url '{raw}'",
            parsed.scheme()
        )));
    }
    Ok(raw.trim_end_matches('/').to_string())
}

fn parse_github_target(target: &str) -> Result<(&str, &str)> {
    let trimmed = target.trim();
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2 {
        return Err(CorvusError::Config(format!(
            "Target GitHub inválido '{target}': se esperaba formato 'owner/repo'"
        )));
    }
    let (owner, repo) = (parts[0], parts[1]);
    for seg in [owner, repo] {
        if seg.is_empty()
            || seg.contains("..")
            || seg.contains('?')
            || seg.contains('#')
            || seg.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(CorvusError::Config(format!(
                "Target GitHub inválido '{target}': segmentos inválidos en 'owner/repo'"
            )));
        }
    }
    Ok((owner, repo))
}

fn parse_positive_issue_id(issue_id: &str) -> Result<u64> {
    let num: u64 = issue_id.trim().parse().map_err(|_| {
        CorvusError::Config(format!(
            "issue_id de GitHub inválido '{issue_id}': debe ser un entero positivo"
        ))
    })?;
    if num == 0 {
        return Err(CorvusError::Config(
            "issue_id de GitHub debe ser mayor que 0".to_string(),
        ));
    }
    Ok(num)
}

fn parse_linear_team_key(team_key: &str) -> Result<&str> {
    let trimmed = team_key.trim();
    if trimmed.is_empty()
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(CorvusError::Config(format!(
            "team_key de Linear inválido '{team_key}': solo caracteres alfanuméricos, '-' o '_'"
        )));
    }
    Ok(trimmed)
}

fn validate_linear_id<'a>(raw: &'a str, field_name: &str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CorvusError::Config(format!(
            "{field_name} de Linear inválido '{raw}'"
        )));
    }
    Ok(trimmed)
}

fn validate_non_empty<'a>(raw: &'a str, err_msg: &str) -> Result<&'a str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CorvusError::Config(err_msg.to_string()));
    }
    Ok(trimmed)
}

fn parse_github_issue(item: &Value) -> Result<ExternalIssue> {
    let number = item.get("number").and_then(Value::as_u64);
    let id = item
        .get("id")
        .and_then(value_to_string)
        .or_else(|| number.map(|n| n.to_string()))
        .ok_or_else(|| {
            CorvusError::Llm("Incidencia GitHub sin campo 'id' ni 'number'".to_string())
        })?;

    let number_or_key = number.map(|n| n.to_string()).unwrap_or_else(|| id.clone());

    let title = item
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let body = item
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state = item
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("open")
        .to_string();
    let url = item
        .get("html_url")
        .and_then(Value::as_str)
        .or_else(|| item.get("url").and_then(Value::as_str))
        .unwrap_or_default()
        .to_string();
    let labels = extract_labels(item.get("labels"));
    let author = item
        .pointer("/user/login")
        .and_then(Value::as_str)
        .map(str::to_string);

    Ok(ExternalIssue {
        provider: ExternalProvider::GitHub,
        id,
        number_or_key,
        title,
        body,
        state,
        url,
        labels,
        author,
    })
}

fn parse_linear_issue(node: &Value) -> Result<ExternalIssue> {
    let identifier = node
        .get("identifier")
        .and_then(Value::as_str)
        .map(str::to_string);
    let id = node
        .get("id")
        .and_then(value_to_string)
        .or_else(|| identifier.clone())
        .ok_or_else(|| {
            CorvusError::Llm("Incidencia Linear sin campo 'id' ni 'identifier'".to_string())
        })?;
    let number_or_key = identifier.unwrap_or_else(|| id.clone());
    let title = node
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let body = node
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let state = node
        .pointer("/state/name")
        .and_then(Value::as_str)
        .or_else(|| node.get("state").and_then(Value::as_str))
        .unwrap_or("unknown")
        .to_string();
    let url = node
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let labels = extract_labels(node.get("labels"));
    let author = node
        .pointer("/creator/name")
        .and_then(Value::as_str)
        .or_else(|| node.pointer("/creator/displayName").and_then(Value::as_str))
        .map(str::to_string);

    Ok(ExternalIssue {
        provider: ExternalProvider::Linear,
        id,
        number_or_key,
        title,
        body,
        state,
        url,
        labels,
        author,
    })
}

fn check_graphql_errors(payload: &Value) -> Result<()> {
    let Some(errors) = payload.get("errors").and_then(Value::as_array) else {
        return Ok(());
    };
    if errors.is_empty() {
        return Ok(());
    }
    let messages: Vec<&str> = errors
        .iter()
        .filter_map(|e| e.get("message").and_then(Value::as_str))
        .collect();
    let joined = if messages.is_empty() {
        "error GraphQL desconocido".to_string()
    } else {
        messages.join("; ")
    };
    Err(CorvusError::Llm(format!(
        "Error GraphQL en Linear: {joined}"
    )))
}

fn extract_labels(raw: Option<&Value>) -> Vec<String> {
    let Some(val) = raw else {
        return Vec::new();
    };
    let arr = val
        .get("nodes")
        .and_then(Value::as_array)
        .or_else(|| val.as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("name").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .collect()
}

fn value_to_string(val: &Value) -> Option<String> {
    match val {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn redact_placeholder(text: &str, placeholder: &str) -> String {
    if placeholder.is_empty() || !text.contains(placeholder) {
        text.to_string()
    } else {
        text.replace(placeholder, "[REDACTED]")
    }
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let mut chars = input.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}... [truncado]")
    } else {
        truncated
    }
}
