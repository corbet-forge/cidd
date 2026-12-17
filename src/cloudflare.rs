//! The Cloudflare Workers provider: read deployments and post percentage deployments over `cidf`'s `Http`.

use crate::secret::Secret;
use crate::{Error, Result};
use cidf::http::{Http, Method, Request, Response};
use serde_json::{json, Value};
use std::sync::Arc;

const BASE: &str = "https://api.cloudflare.com/client/v4";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub version_id: String,
    pub percentage: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deployment {
    pub id: String,
    pub created_on: String,
    pub strategy: String,
    pub versions: Vec<Version>,
}

/// The provider operations delivery needs. Tests use a recording fake.
pub trait Provider: Send + Sync {
    /// Deployments of the Worker, newest first. An empty list means the Worker has never been deployed.
    fn deployments(&self, account: &str, worker: &str) -> Result<Vec<Deployment>>;

    /// Post one deployment in the `percentage` strategy.
    fn deploy(
        &self,
        account: &str,
        worker: &str,
        versions: &[(String, u8)],
        message: &str,
    ) -> Result<()>;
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
        Request::new(method, self.url(account, worker))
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
            .send(&self.request(Method::Get, account, worker))?;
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
        versions: &[(String, u8)],
        message: &str,
    ) -> Result<()> {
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
        let answer = self.http.send(&request)?;
        let value = parse_json(&answer)?;
        check_success(&value, answer.status)?;
        Ok(())
    }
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
                let pct = v.get("percentage").and_then(Value::as_u64).ok_or_else(|| {
                    Error::CloudflareStatus {
                        status: 200,
                        body: "version has no percentage".into(),
                    }
                })?;
                let percentage = u8::try_from(pct).map_err(|_| Error::CloudflareStatus {
                    status: 200,
                    body: format!("percentage {pct} is out of range"),
                })?;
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
            &[("new".into(), 100)],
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
        assert_eq!(body["versions"][0]["percentage"], 100);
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
                &[("new".into(), 100)],
                "run",
            )
            .unwrap_err()
            .to_string();
        assert!(err.contains("10042"), "{err}");
        assert!(err.contains("bad deployment"), "{err}");
    }
}
