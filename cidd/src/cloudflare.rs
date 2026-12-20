//! The Cloudflare Workers provider: read deployments and post percentage deployments over `cidf`'s `Http`.

use crate::secret::Secret;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request, Response};
use serde_json::{json, Value};
use std::sync::Arc;

const BASE: &str = "https://api.cloudflare.com/client/v4";

#[derive(Debug, Clone, PartialEq)]
pub struct Version {
    pub version_id: String,
    pub percentage: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Deployment {
    pub id: String,
    pub created_on: String,
    pub strategy: String,
    pub versions: Vec<Version>,
}

/// The provider factory of a delivery: opens the Cloudflare token from the credentials when `deliver` or
/// `rollback` calls it, which they do only after every gate has passed.
pub fn provider_factory(
    http: Arc<dyn Http>,
    tokens: crate::secret::TokenSource,
) -> impl FnOnce(&crate::permit::PermitTarget) -> Result<Box<dyn Provider>> {
    move |_permit| {
        let credential = tokens.open(crate::secret::Credential::Cloudflare)?;
        Ok(Box::new(Cloudflare::new(http, credential)))
    }
}

/// The provider operations delivery needs. Tests use a recording fake.
pub trait Provider: Send + Sync {
    /// Deployments of the Worker, newest first. An empty list means the Worker has never been deployed.
    fn deployments(&self, account: &str, worker: &str) -> Result<Vec<Deployment>>;

    /// Post one deployment in the `percentage` strategy and return the deployment that was written.
    fn deploy(
        &self,
        account: &str,
        worker: &str,
        versions: &[(String, f64)],
        message: &str,
    ) -> Result<Deployment>;

    /// The 40-hex commit recorded in a version's `workers/message` annotation, or `None` for a hand-deployed
    /// version.
    fn version_commit(
        &self,
        account: &str,
        worker: &str,
        version_id: &str,
    ) -> Result<Option<String>>;
}

/// The real Cloudflare API implementation.
pub struct Cloudflare {
    http: Arc<dyn Http>,
    credential: Secret,
}

impl Cloudflare {
    pub fn new(http: Arc<dyn Http>, credential: Secret) -> Self {
        Self { http, credential }
    }

    fn url(&self, account: &str, worker: &str) -> String {
        format!(
            "{BASE}/accounts/{}/workers/scripts/{}/deployments",
            cidf::url::encode_path(account),
            cidf::url::encode_path(worker)
        )
    }

    fn request(&self, method: Method, account: &str, worker: &str) -> Request {
        self.request_url(method, self.url(account, worker))
    }

    fn request_url(&self, method: Method, url: String) -> Request {
        Request::new(method, url)
            .header(
                "Authorization",
                format!("Bearer {}", self.credential.expose()),
            )
            .header("Accept", "application/json")
    }
}

impl Provider for Cloudflare {
    fn deployments(&self, account: &str, worker: &str) -> Result<Vec<Deployment>> {
        let answer = self
            .http
            .send(&self.request(Method::Get, account, worker))
            .map_err(cloudflare_request_error)?;
        let value = parse_json(&answer)?;
        if has_error_code(&value, 10007) {
            return Ok(Vec::new());
        }
        check_success(&value, answer.status)?;
        parse_deployments(&value)
    }

    fn deploy(
        &self,
        account: &str,
        worker: &str,
        versions: &[(String, f64)],
        message: &str,
    ) -> Result<Deployment> {
        let list: Vec<Value> = versions
            .iter()
            .map(|(id, percentage)| json!({"version_id": id, "percentage": percentage}))
            .collect();
        let body = json!({
            "strategy": "percentage",
            "versions": list,
            "annotations": {"workers/message": message},
        });
        let request = self.request(Method::Post, account, worker).json(&body);
        let answer = self.http.send(&request).map_err(cloudflare_request_error)?;
        let value = parse_json(&answer)?;
        check_success(&value, answer.status)?;
        let result = value.get("result").unwrap_or(&Value::Null);
        let parsed_versions = result
            .get("versions")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|v| {
                        Some(Version {
                            version_id: v.get("version_id")?.as_str()?.to_owned(),
                            percentage: v.get("percentage")?.as_f64()?,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .filter(|list| !list.is_empty())
            .unwrap_or_else(|| {
                versions
                    .iter()
                    .map(|(id, percentage)| Version {
                        version_id: id.clone(),
                        percentage: *percentage,
                    })
                    .collect()
            });
        Ok(Deployment {
            id: result
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created_on: result
                .get("created_on")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            strategy: result
                .get("strategy")
                .and_then(Value::as_str)
                .unwrap_or("percentage")
                .to_owned(),
            versions: parsed_versions,
        })
    }

    fn version_commit(
        &self,
        account: &str,
        worker: &str,
        version_id: &str,
    ) -> Result<Option<String>> {
        let url = format!(
            "{BASE}/accounts/{}/workers/scripts/{}/versions/{}",
            cidf::url::encode_path(account),
            cidf::url::encode_path(worker),
            cidf::url::encode_path(version_id)
        );
        let answer = self
            .http
            .send(&self.request_url(Method::Get, url))
            .map_err(cloudflare_request_error)?;
        let value = parse_json(&answer)?;
        check_success(&value, answer.status)?;
        let result = value.get("result");
        let message = result
            .and_then(|result| result.get("metadata"))
            .and_then(|metadata| metadata.get("annotations"))
            .and_then(|annotations| annotations.get("workers/message"))
            .or_else(|| {
                result
                    .and_then(|result| result.get("annotations"))
                    .and_then(|annotations| annotations.get("workers/message"))
            })
            .and_then(Value::as_str);
        let Some(first) = message.and_then(|m| m.split_whitespace().next()) else {
            return Ok(None);
        };
        if first.len() == 40 && first.bytes().all(|b| b.is_ascii_hexdigit()) {
            Ok(Some(first.to_owned()))
        } else {
            Ok(None)
        }
    }
}

fn cloudflare_request_error(error: cidf::Error) -> Error {
    let message = match error {
        cidf::Error::Transport { detail, .. } => {
            format!("the Cloudflare API could not be reached: {detail}")
        }
        other => other.to_string().replace("the forge", "Cloudflare"),
    };
    Error::CloudflareTransport(message)
}

fn parse_json(answer: &Response) -> Result<Value> {
    serde_json::from_slice(&answer.body).map_err(|e| Error::CloudflareStatus {
        status: answer.status,
        body: format!("not JSON ({e}): {}", answer.excerpt()),
    })
}

fn has_error_code(value: &Value, code: i64) -> bool {
    value
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|e| e.get("code").and_then(Value::as_i64) == Some(code))
        })
}

fn check_success(value: &Value, status: u16) -> Result<()> {
    if value.get("success").and_then(Value::as_bool) == Some(true) {
        return Ok(());
    }
    if let Some(errors) = value.get("errors").and_then(Value::as_array) {
        if let Some(first) = errors.first() {
            let code = first.get("code").and_then(Value::as_i64).unwrap_or(0);
            let message = first
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message")
                .to_owned();
            return Err(Error::Cloudflare { code, message });
        }
    }
    Err(Error::CloudflareStatus {
        status,
        body: value.to_string(),
    })
}

fn parse_deployments(value: &Value) -> Result<Vec<Deployment>> {
    let list = value
        .get("result")
        .and_then(|r| r.get("deployments"))
        .and_then(Value::as_array)
        .ok_or_else(|| Error::CloudflareStatus {
            status: 200,
            body: "answer has no result.deployments list".into(),
        })?;
    let mut deployments = Vec::with_capacity(list.len());
    for item in list {
        let versions = item
            .get("versions")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::CloudflareStatus {
                status: 200,
                body: "deployment has no versions list".into(),
            })?
            .iter()
            .map(|v| {
                let version_id = v
                    .get("version_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| Error::CloudflareStatus {
                        status: 200,
                        body: "version has no version_id".into(),
                    })?
                    .to_owned();
                let percentage = v.get("percentage").and_then(Value::as_f64).ok_or_else(|| {
                    Error::CloudflareStatus {
                        status: 200,
                        body: "version has no percentage".into(),
                    }
                })?;
                if !(0.0..=100.0).contains(&percentage) {
                    return Err(Error::CloudflareStatus {
                        status: 200,
                        body: format!("percentage {percentage} is out of range"),
                    });
                }
                Ok(Version {
                    version_id,
                    percentage,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        deployments.push(Deployment {
            id: item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created_on: item
                .get("created_on")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            strategy: item
                .get("strategy")
                .and_then(Value::as_str)
                .unwrap_or("percentage")
                .to_owned(),
            versions,
        });
    }
    Ok(deployments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cidf::http::{Http, Request, Response};
    use std::sync::Mutex;

    struct FakeHttp {
        answers: Mutex<Vec<(u16, Value)>>,
        seen: Mutex<Vec<Request>>,
    }

    impl FakeHttp {
        fn new(answers: Vec<(u16, Value)>) -> Self {
            Self {
                answers: Mutex::new(answers),
                seen: Mutex::new(Vec::new()),
            }
        }
    }

    impl Http for FakeHttp {
        fn send(&self, request: &Request) -> cidf::Result<Response> {
            self.seen.lock().unwrap().push(request.clone());
            let mut answers = self.answers.lock().unwrap();
            let (status, value) = answers.remove(0);
            Ok(Response {
                status,
                headers: vec![("content-type".into(), "application/json".into())],
                body: value.to_string().into_bytes(),
                url: request.url.clone(),
            })
        }
    }

    #[test]
    fn reads_deployments_and_posts_a_percentage_deployment() {
        let http = Arc::new(FakeHttp::new(vec![
            (
                200,
                json!({"success": true, "result": {"deployments": [{
                    "id": "dep1", "created_on": "2026-12-17T00:00:00Z", "strategy": "percentage",
                    "versions": [{"version_id": "old", "percentage": 100}]
                }]}}),
            ),
            (200, json!({"success": true, "result": {}})),
        ]));
        let cf = Cloudflare::new(http.clone(), Secret::new("cf-token-value"));
        let deployments = cf
            .deployments("0123456789abcdef0123456789abcdef", "site")
            .unwrap();
        assert_eq!(deployments.len(), 1);
        assert_eq!(deployments[0].versions[0].version_id, "old");
        cf.deploy(
            "0123456789abcdef0123456789abcdef",
            "site",
            &[("new".into(), 100.0)],
            "run-1",
        )
        .unwrap();
        let seen = http.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        for request in seen.iter() {
            assert!(request.url.starts_with(BASE));
            let auth = request
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                .unwrap();
            assert_eq!(auth.1, "Bearer cf-token-value");
            for (k, v) in &request.headers {
                if !k.eq_ignore_ascii_case("authorization") {
                    assert!(!v.contains("cf-token-value"));
                    assert!(!request.url.contains("cf-token-value"));
                }
            }
        }
        assert_eq!(seen[1].method, Method::Post);
        let body: Value = serde_json::from_slice(seen[1].body.as_ref().unwrap()).unwrap();
        assert_eq!(body["strategy"], "percentage");
        assert_eq!(body["versions"][0]["version_id"], "new");
        assert_eq!(body["versions"][0]["percentage"], 100.0);
        assert_eq!(body["annotations"]["workers/message"], "run-1");
    }

    #[test]
    fn missing_worker_10007_is_no_deployments() {
        let http = Arc::new(FakeHttp::new(vec![(
            404,
            json!({"success": false, "errors": [{"code": 10007, "message": "scripts/site not found"}]}),
        )]));
        let cf = Cloudflare::new(http, Secret::new("t"));
        assert!(cf
            .deployments("0123456789abcdef0123456789abcdef", "site")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn cloudflare_transport_error_does_not_say_forge() {
        struct FailingHttp;
        impl Http for FailingHttp {
            fn send(&self, _request: &Request) -> cidf::Result<Response> {
                Err(cidf::Error::Transport {
                    kind: cidf::TransportKind::Timeout,
                    detail: "timed out".into(),
                })
            }
        }
        let cf = Cloudflare::new(Arc::new(FailingHttp), Secret::new("t"));
        let error = cf
            .deployments("0123456789abcdef0123456789abcdef", "site")
            .unwrap_err()
            .to_string();
        assert!(!error.contains("forge"), "{error}");
        assert!(error.contains("Cloudflare"), "{error}");
        assert!(error.contains("timed out"), "{error}");
    }

    #[test]
    fn cloudflare_error_names_code_and_message() {
        let http = Arc::new(FakeHttp::new(vec![(
            400,
            json!({"success": false, "errors": [{"code": 10042, "message": "bad deployment"}]}),
        )]));
        let cf = Cloudflare::new(http, Secret::new("t"));
        let err = cf
            .deploy(
                "0123456789abcdef0123456789abcdef",
                "site",
                &[("new".into(), 100.0)],
                "run",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("10042"), "{err}");
        assert!(err.contains("bad deployment"), "{err}");
    }

    #[test]
    fn reads_fractional_percentages() {
        let http = Arc::new(FakeHttp::new(vec![(
            200,
            json!({"success": true, "result": {"deployments": [{
                "id": "dep1", "created_on": "2026-12-17T00:00:00Z", "strategy": "percentage",
                "versions": [{"version_id": "old", "percentage": 99.5}, {"version_id": "new", "percentage": 0.5}]
            }]}}),
        )]));
        let cf = Cloudflare::new(http, Secret::new("t"));
        let deployments = cf
            .deployments("0123456789abcdef0123456789abcdef", "site")
            .unwrap();
        assert_eq!(deployments[0].versions[0].percentage, 99.5);
        assert_eq!(deployments[0].versions[1].percentage, 0.5);
    }

    #[test]
    fn version_commit_reads_the_first_word_of_the_message() {
        let commit = "0123456789abcdef0123456789abcdef01234567";
        let account = "0123456789abcdef0123456789abcdef";
        let http = Arc::new(FakeHttp::new(vec![
            (
                200,
                json!({"success": true, "result": {"id": "v1", "metadata": {"annotations": {
                    "workers/message": format!("{commit} run-1")
                }}}}),
            ),
            (
                200,
                json!({"success": true, "result": {"id": "v2", "metadata": {"annotations": {
                    "workers/message": "deployed by hand"
                }}}}),
            ),
            (
                200,
                json!({"success": true, "result": {"id": "v3", "metadata": {"annotations": {}}}}),
            ),
            (
                200,
                json!({"success": true, "result": {"id": "v4", "annotations": {
                    "workers/message": format!("{commit} top-level")
                }}}),
            ),
        ]));
        let cf = Cloudflare::new(http.clone(), Secret::new("cf-token-value"));
        assert_eq!(
            cf.version_commit(account, "site", "v1").unwrap(),
            Some(commit.to_owned())
        );
        assert_eq!(cf.version_commit(account, "site", "v2").unwrap(), None);
        assert_eq!(cf.version_commit(account, "site", "v3").unwrap(), None);
        assert_eq!(
            cf.version_commit(account, "site", "v4").unwrap(),
            Some(commit.to_owned())
        );
        let seen = http.seen.lock().unwrap();
        assert_eq!(seen[0].method, Method::Get);
        assert_eq!(
            seen[0].url,
            format!("{BASE}/accounts/{account}/workers/scripts/site/versions/v1")
        );
        assert!(seen[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && v == "Bearer cf-token-value"));
    }
}
