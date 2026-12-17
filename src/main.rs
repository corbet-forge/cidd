use anyhow::{Context, Result};
use cidd::check;
use cidd::cloudflare::{Cloudflare, Provider};
use cidd::deliver::{self, DeliverRequest, Dependencies, Mode, RollbackRequest, RunResult};
use cidd::permit::{Permit, PermitTarget};
use cidd::probe;
use cidd::secret::Secret;
use cidd::uploader::{UploadRequest, Uploader};
use cidf::http::{Client, Http, Redirects, Settings};
use cidf::{Api, RepoId, Token};
use clap::{Args, Parser, Subcommand, ValueEnum};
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
    /// Operator-owned permit JSON file.
    #[arg(long)]
    permit: PathBuf,
    /// Directory holding credential files named by the permit.
    #[arg(long)]
    credentials_dir: PathBuf,
    /// Directory holding the lock and unfinished-run state files.
    #[arg(long)]
    state_dir: PathBuf,
    /// File holding the forge token.
    #[arg(long)]
    forge_token_file: PathBuf,
    /// Seconds to wait for the new version to answer at the identity path.
    #[arg(long, default_value_t = 120)]
    deadline_secs: u64,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum ModeArg {
    Operator,
    Ci,
}

#[derive(Args)]
struct DeliverArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Upload and stop without staging, verifying, promoting or writing a journal.
    #[arg(long)]
    dry_run: bool,
    /// Build journal SHA256SUMS expected from the release builder (required in every mode).
    #[arg(long)]
    expect_sums: Option<PathBuf>,
    /// Delivery mode (operator or ci); --expect-sums is required in both.
    #[arg(long, value_enum, default_value_t = ModeArg::Operator)]
    mode: ModeArg,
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

struct ForgeSetup {
    api: Box<dyn Api>,
    http: Arc<dyn Http>,
    repo: RepoId,
}

fn validate_inputs(common: &CommonArgs) -> Result<()> {
    deliver::validate_run_id(&common.run)?;
    deliver::validate_target_name(&common.target)?;
    deliver::validate_commit(&common.commit)?;
    Ok(())
}

fn connect(common: &CommonArgs) -> Result<ForgeSetup> {
    let repo = RepoId::parse(&common.repo)
        .with_context(|| format!("cannot read repository {:?}", common.repo))?;
    let token = Secret::from_file(&common.forge_token_file)
        .with_context(|| "cannot read the forge token")?;
    let http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(60),
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let forge = match cidf::known(&common.forge, None)? {
        Some(forge) => forge,
        None => cidf::detect(http.as_ref(), &common.forge, None)?,
    };
    let api = cidf::connect(forge, http.clone(), Some(Token::new(token.expose())));
    Ok(ForgeSetup { api, http, repo })
}

fn provider_factory(
    credentials_dir: PathBuf,
    http: Arc<dyn Http>,
) -> impl FnOnce(&PermitTarget) -> cidd::Result<Box<dyn Provider>> {
    move |permit: &PermitTarget| {
        let credential = Secret::from_file(credentials_dir.join(&permit.credential))?;
        Ok(Box::new(Cloudflare::new(http.clone(), credential)))
    }
}

/// Uploads through Cloudflare's API (`cidd::upload`), with the permit's credential read from the operator's
/// credentials directory at the moment of the upload.
struct ApiUploader {
    http: Arc<dyn Http>,
    credentials_dir: PathBuf,
}

impl Uploader for ApiUploader {
    fn upload(&self, req: &UploadRequest) -> cidd::Result<String> {
        let token = Secret::from_file(self.credentials_dir.join(&req.credential))?;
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
    if args.expect_sums.is_none() {
        anyhow::bail!("--expect-sums is required in every mode");
    }
    let permit = Permit::from_file(&common.permit)?;
    let setup = connect(&common)?;
    let checks_http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: cidd::checks::CHECK_REQUEST_TIMEOUT,
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let cloudflare_http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(10),
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let interrupted = install_signals()?;
    let request = DeliverRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        permit,
        credentials_dir: common.credentials_dir.clone(),
        state_dir: common.state_dir,
        dry_run: args.dry_run,
        expect_sums: args.expect_sums,
        mode: match args.mode {
            ModeArg::Operator => Mode::Operator,
            ModeArg::Ci => Mode::Ci,
        },
        deadline_secs: common.deadline_secs,
        interrupt: Some(interrupted),
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        http: checks_http.as_ref(),
    };
    let uploader = ApiUploader {
        http: setup.http.clone(),
        credentials_dir: common.credentials_dir.clone(),
    };
    let make_provider = provider_factory(common.credentials_dir, cloudflare_http);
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
    let permit = Permit::from_file(&common.permit)?;
    let setup = connect(&common)?;
    let checks_http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: cidd::checks::CHECK_REQUEST_TIMEOUT,
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let cloudflare_http: Arc<dyn Http> = Arc::new(Client::with(Settings {
        user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
        timeout: Duration::from_secs(10),
        redirects: Redirects::None,
        https_only: true,
        ambient_proxy: false,
        ..Settings::default()
    }));
    let interrupted = install_signals()?;
    let request = RollbackRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        to_version: args.to_version,
        permit,
        credentials_dir: common.credentials_dir.clone(),
        state_dir: common.state_dir,
        deadline_secs: common.deadline_secs,
        interrupt: Some(interrupted),
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        http: checks_http.as_ref(),
    };
    let make_provider = provider_factory(common.credentials_dir, cloudflare_http);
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
