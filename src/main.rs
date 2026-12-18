use anyhow::{Context, Result};
use cidd::check;
use cidd::cloudflare::{Cloudflare, Provider};
use cidd::deliver::{self, DeliverRequest, Dependencies, Origin, RollbackRequest, RunResult};
use cidd::guard::{ForgejoFacts, GitPermitSource};
use cidd::permit::PermitTarget;
use cidd::probe;
use cidd::secret::{Secret, CLOUDFLARE_TOKEN_VAR, FORGE_TOKEN_VAR, SSH_COMMAND_VAR};
use cidd::uploader::{UploadRequest, Uploader};
use cidf::http::{Client, Http, Redirects, Settings};
use cidf::{Api, RepoId, Token};
use clap::{Args, Parser, Subcommand};
use signal_hook::consts::signal::{SIGINT, SIGTERM};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "cidd",
    version,
    about = "Deliver a published release, prove it, record it, roll back"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Deliver a release to one target.
    Deliver(DeliverArgs),
    /// Roll a target back to an explicit version by hand.
    Rollback(RollbackArgs),
    /// Check declarations in a repository checkout without a credential or provider network.
    Check(CheckArgs),
    /// Probe Cloudflare's API with a scratch Worker that is always deleted.
    Probe(ProbeArgs),
}

#[derive(Args)]
struct ProbeArgs {
    /// Cloudflare account id (32 hex characters).
    #[arg(long)]
    account: String,
    /// File holding the Cloudflare API token; must not be readable by group or others.
    #[arg(long)]
    credential_file: PathBuf,
    /// Scratch Worker name starting with cidd-probe- (default: cidd-probe-<8 random hex>).
    #[arg(long)]
    name: Option<String>,
}

#[derive(Args)]
struct CheckArgs {
    /// Root of the repository checkout.
    #[arg(long)]
    repo_root: PathBuf,
}

#[derive(Args)]
struct CommonArgs {
    /// Forge base URL.
    #[arg(long)]
    forge: String,
    /// Repository as owner/name.
    #[arg(long)]
    repo: String,
    /// The 40-hex commit whose release is delivered (or whose current version is journaled on rollback).
    #[arg(long)]
    commit: String,
    /// Target name from .ci/delivery.toml.
    #[arg(long)]
    target: String,
    /// Run identifier.
    #[arg(long)]
    run: String,
    /// The product family's private declarations repository as an ssh:// URL; it holds delivery/<repository>.toml.
    /// Read with git over the job's read-only fetch key (GIT_SSH_COMMAND).
    #[arg(long)]
    permit_repo: String,
    /// Seconds to wait for the new version to answer at the identity path.
    #[arg(long, default_value_t = 120)]
    deadline_secs: u64,
}

#[derive(Args)]
struct DeliverArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Upload and stop without staging, verifying, promoting or writing a journal.
    #[arg(long)]
    dry_run: bool,
    /// The SHA256SUMS of the same commit's release, as the release job published them.
    #[arg(long)]
    expect_sums: PathBuf,
}

#[derive(Args)]
struct RollbackArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Version id to deploy at 100% and verify.
    #[arg(long)]
    to_version: String,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    match cli.command {
        Command::Deliver(args) => run_deliver(args),
        Command::Rollback(args) => run_rollback(args),
        Command::Check(args) => run_check(args),
        Command::Probe(args) => run_probe(args),
    }
}

fn run_probe(args: ProbeArgs) -> Result<ExitCode> {
    if !cidd::permit::is_account(&args.account) {
        anyhow::bail!("account {:?} must be 32 hex characters", args.account);
    }
    let name = args.name.unwrap_or_else(probe::default_name);
    if !probe::is_probe_name(&name) {
        anyhow::bail!(
            "probe Worker name {:?} must start with \"cidd-probe-\" and match ^[a-z][a-z0-9-]{{0,62}}$",
            name
        );
    }
    let token = Secret::from_file(&args.credential_file)
        .with_context(|| "cannot read the Cloudflare credential")?;
    let http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(60),
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let interrupted = install_signals()?;
    // Named before anything is created: if this process is killed hard (SIGKILL, power), the operator knows
    // exactly which Worker to delete.
    eprintln!(
        "probe: scratch Worker {name} in account {}; if this run is killed before it ends, delete it: \
         DELETE https://api.cloudflare.com/client/v4/accounts/{}/workers/scripts/{name}",
        args.account, args.account
    );
    let report = probe::probe(http.as_ref(), &token, &args.account, &name, &interrupted);
    for line in report.human_lines() {
        eprintln!("{line}");
    }
    if report.delete_failed {
        eprintln!("{}", report.delete_failure_message());
    }
    println!("{}", serde_json::to_string(&report)?);
    Ok(ExitCode::from(report.exit_code()))
}

fn run_check(args: CheckArgs) -> Result<ExitCode> {
    let report = check::check_repo(&args.repo_root)?;
    if !report.delivery_present {
        println!("ok: no delivery targets");
        return Ok(ExitCode::SUCCESS);
    }
    if report.problems.is_empty() {
        println!(
            "ok: {} targets, {} programs",
            report.targets, report.programs
        );
        return Ok(ExitCode::SUCCESS);
    }
    for problem in &report.problems {
        eprintln!("{problem}");
    }
    Ok(ExitCode::FAILURE)
}

/// The job's environment: what the runner says about the run and the tokens the job maps in.
struct JobEnvironment {
    event: String,
    git_ref: String,
    /// `GIT_SSH_COMMAND`: the job's read-only fetch key with pinned host keys.
    ssh_command: String,
}

impl JobEnvironment {
    fn read() -> Result<Self> {
        let var = |name: &str| {
            std::env::var(name)
                .with_context(|| format!("the environment variable {name} is not set"))
        };
        Ok(Self {
            event: var("GITHUB_EVENT_NAME")?,
            git_ref: var("GITHUB_REF")?,
            ssh_command: var(SSH_COMMAND_VAR)?,
        })
    }
}

struct ForgeSetup {
    api: Box<dyn Api>,
    facts: ForgejoFacts,
    permit: GitPermitSource,
    repo: RepoId,
}

fn validate_inputs(common: &CommonArgs) -> Result<()> {
    deliver::validate_run_id(&common.run)?;
    deliver::validate_target_name(&common.target)?;
    deliver::validate_commit(&common.commit)?;
    Ok(())
}

fn http_client(timeout: Duration) -> Arc<dyn Http> {
    Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout,
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }))
}

/// Connect to the forge with the job's token and prepare the permit source (git over SSH). The Cloudflare token
/// is not read here.
fn connect(common: &CommonArgs, environment: &JobEnvironment) -> Result<ForgeSetup> {
    let repo = RepoId::parse(&common.repo)
        .with_context(|| format!("cannot read repository {:?}", common.repo))?;
    let permit = GitPermitSource::new(&common.permit_repo, &environment.ssh_command)?;
    let forge_token =
        Secret::from_env(FORGE_TOKEN_VAR).with_context(|| "cannot read the forge token")?;
    let http = http_client(Duration::from_secs(60));
    let forge = match cidf::known(&common.forge, None)? {
        Some(forge) => forge,
        None => cidf::detect(http.as_ref(), &common.forge, None)?,
    };
    let api = cidf::connect(
        forge.clone(),
        http.clone(),
        Some(Token::new(forge_token.expose())),
    );
    let facts = ForgejoFacts::new(&forge, http, forge_token.expose())?;
    Ok(ForgeSetup {
        api,
        facts,
        permit,
        repo,
    })
}

/// Opens the Cloudflare token from its one environment variable. Called only after the guard, the permit and
/// the first activation have passed.
fn provider_factory(
    http: Arc<dyn Http>,
) -> impl FnOnce(&PermitTarget) -> cidd::Result<Box<dyn Provider>> {
    move |_permit: &PermitTarget| {
        let credential = Secret::from_env(CLOUDFLARE_TOKEN_VAR)?;
        Ok(Box::new(Cloudflare::new(http.clone(), credential)))
    }
}

/// Uploads through Cloudflare's API (`cidd::upload`), with the token read from its environment variable at the
/// moment of the upload.
struct ApiUploader {
    http: Arc<dyn Http>,
}

impl Uploader for ApiUploader {
    fn upload(&self, req: &UploadRequest) -> cidd::Result<String> {
        let token = Secret::from_env(CLOUDFLARE_TOKEN_VAR)?;
        let date = req
            .compatibility_date
            .as_deref()
            .ok_or_else(|| cidd::Error::Uploader("the release has no compatibility_date".into()))?;
        let main = req
            .main
            .as_deref()
            .map(|path| path.strip_prefix("worker/").unwrap_or(path));
        cidd::upload::upload_version(
            self.http.as_ref(),
            &token,
            &cidd::upload::VersionUpload {
                account: &req.account,
                script: &req.worker,
                dir: &req.dir,
                main_module: main,
                compatibility_date: date,
                compatibility_flags: &req.compatibility_flags,
                bindings: &req.bindings,
                assets_config: req.assets_config.clone(),
                tag: &req.tag,
                message: &req.message,
            },
        )
    }
}

fn install_signals() -> Result<Arc<AtomicBool>> {
    let flag = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGTERM, flag.clone())?;
    signal_hook::flag::register(SIGINT, flag.clone())?;
    Ok(flag)
}

fn run_deliver(args: DeliverArgs) -> Result<ExitCode> {
    let common = args.common;
    validate_inputs(&common)?;
    let environment = JobEnvironment::read()?;
    let setup = connect(&common, &environment)?;
    let checks_http = http_client(cidd::checks::CHECK_REQUEST_TIMEOUT);
    let cloudflare_http = http_client(Duration::from_secs(10));
    let interrupted = install_signals()?;
    let request = DeliverRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        origin: Origin {
            event: environment.event,
            git_ref: environment.git_ref,
        },
        dry_run: args.dry_run,
        expect_sums: args.expect_sums,
        deadline_secs: common.deadline_secs,
        interrupt: Some(interrupted),
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        facts: &setup.facts,
        permit: &setup.permit,
        http: checks_http.as_ref(),
    };
    let uploader = ApiUploader {
        http: http_client(Duration::from_secs(60)),
    };
    let make_provider = provider_factory(cloudflare_http);
    let result = deliver::deliver(
        &request,
        &deps,
        make_provider,
        &uploader,
        &|delay: Duration| std::thread::sleep(delay),
    )?;
    finish(result)
}

fn run_rollback(args: RollbackArgs) -> Result<ExitCode> {
    let common = args.common;
    validate_inputs(&common)?;
    let environment = JobEnvironment::read()?;
    let setup = connect(&common, &environment)?;
    let checks_http = http_client(cidd::checks::CHECK_REQUEST_TIMEOUT);
    let cloudflare_http = http_client(Duration::from_secs(10));
    let interrupted = install_signals()?;
    let request = RollbackRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        to_version: args.to_version,
        origin: Origin {
            event: environment.event,
            git_ref: environment.git_ref,
        },
        deadline_secs: common.deadline_secs,
        interrupt: Some(interrupted),
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        facts: &setup.facts,
        permit: &setup.permit,
        http: checks_http.as_ref(),
    };
    let make_provider = provider_factory(cloudflare_http);
    let result = deliver::rollback(&request, &deps, make_provider, &|delay: Duration| {
        std::thread::sleep(delay)
    })?;
    finish(result)
}

fn finish(result: RunResult) -> Result<ExitCode> {
    if result.dry_run {
        println!("{}", serde_json::to_string_pretty(&result.journal)?);
    }
    if !result.ok {
        eprintln!("delivery outcome: {}", result.journal.outcome);
        return Ok(ExitCode::FAILURE);
    }
    Ok(ExitCode::SUCCESS)
}
