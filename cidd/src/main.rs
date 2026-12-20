use anyhow::{Context, Result};
use cidd::check;
use cidd::cloudflare::provider_factory;
use cidd::deliver::{self, DeliverRequest, Dependencies, Origin, RollbackRequest, RunResult};
use cidd::guard::{ForgejoFacts, GitPermitSource};
use cidd::probe;
use cidd::release::HttpDownload;
use cidd::secret::{Credential, Secret, TokenSource, SSH_COMMAND_VAR};
use cidd::uploader::ApiUploader;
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
    /// Directory with the credential files `cloudflare-token`, `forge-token` and (optional) `package-token`;
    /// default `$CREDENTIALS_DIRECTORY`. Without either, the environment variables CIDD_CLOUDFLARE_TOKEN,
    /// CIDD_FORGE_TOKEN and CIDD_PACKAGE_TOKEN are read (tests and development only).
    #[arg(long)]
    credentials_dir: Option<PathBuf>,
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
    /// The SHA256SUMS the release job of the same commit produced, held by something other than the release (job
    /// mode and tests). Without it the release's own SHA256SUMS is the reference.
    #[arg(long)]
    expect_sums: Option<PathBuf>,
    /// The build unit's spool (release.json, SHA256SUMS, bundle.tar.gz of one commit and program), for a target
    /// whose permit says source = "spool". An absolute path without a symlink; only read.
    #[arg(long, requires = "bundle_owner")]
    bundle_dir: Option<PathBuf>,
    /// The build unit's account (name or numeric uid): the spool must be owned by it or by root.
    #[arg(long, requires = "bundle_dir")]
    bundle_owner: Option<String>,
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

/// The run's environment: what a job runner says about the run (absent in a delivery unit) and the SSH command
/// that reads the permit.
struct JobEnvironment {
    event: Option<String>,
    git_ref: Option<String>,
    /// `GIT_SSH_COMMAND`: the read-only fetch key with pinned host keys.
    ssh_command: String,
}

impl JobEnvironment {
    fn read() -> Result<Self> {
        let optional = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        Ok(Self {
            event: optional("GITHUB_EVENT_NAME"),
            git_ref: optional("GITHUB_REF"),
            ssh_command: std::env::var(SSH_COMMAND_VAR).with_context(|| {
                format!("the environment variable {SSH_COMMAND_VAR} is not set")
            })?,
        })
    }
}

struct ForgeSetup {
    api: Box<dyn Api>,
    journal: Box<dyn Api>,
    facts: ForgejoFacts,
    permit: GitPermitSource,
    repo: RepoId,
    tokens: TokenSource,
    download: HttpDownload,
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

/// Connect to the forge with the forge token (the package-write token for the journal) and prepare the permit
/// source (git over SSH). The Cloudflare token is not read here.
fn connect(common: &CommonArgs, environment: &JobEnvironment) -> Result<ForgeSetup> {
    let repo = RepoId::parse(&common.repo)
        .with_context(|| format!("cannot read repository {:?}", common.repo))?;
    let permit = GitPermitSource::new(&common.permit_repo, &environment.ssh_command)?;
    let tokens = TokenSource::resolve(common.credentials_dir.clone());
    let forge_token = tokens
        .open(Credential::Forge)
        .with_context(|| "cannot read the forge token")?;
    let package_token = tokens
        .open_package()
        .with_context(|| "cannot read the package token")?;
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
    let journal = cidf::connect(
        forge.clone(),
        http.clone(),
        Some(Token::new(package_token.expose())),
    );
    let facts = ForgejoFacts::new(&forge, http, forge_token.expose())?;
    let download = HttpDownload {
        // A release asset may be served from the forge itself or through a redirect; the credential goes only to
        // the forge's own origin (`cidf` strips it across origins).
        http: Arc::new(Client::with(Settings {
            user_agent: concat!("cidd/", env!("CARGO_PKG_VERSION")).to_owned(),
            timeout: Duration::from_secs(120),
            limit: cidd::release::MAX_ASSET_DOWNLOAD,
            redirects: Redirects::Follow(3),
            https_only: true,
            ambient_proxy: false,
            ..Settings::default()
        })),
        forge_base: forge.base.clone(),
        token: forge_token.clone(),
    };
    Ok(ForgeSetup {
        download,
        api,
        journal,
        facts,
        permit,
        repo,
        tokens,
    })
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
        spool: match (args.bundle_dir, args.bundle_owner) {
            (Some(dir), Some(owner)) => Some(cidd::spool::SpoolConfig {
                dir,
                owner: cidd::spool::resolve_owner(&owner)?,
                ancestors_also_owned_by: Vec::new(),
            }),
            _ => None,
        },
        deadline_secs: common.deadline_secs,
        interrupt: Some(interrupted),
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        facts: &setup.facts,
        permit: &setup.permit,
        journal: setup.journal.as_ref(),
        download: &setup.download,
        http: checks_http.as_ref(),
    };
    let uploader = ApiUploader {
        http: http_client(Duration::from_secs(60)),
        tokens: setup.tokens.clone(),
    };
    let make_provider = provider_factory(cloudflare_http, setup.tokens.clone());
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
        journal: setup.journal.as_ref(),
        download: &setup.download,
        http: checks_http.as_ref(),
    };
    let make_provider = provider_factory(cloudflare_http, setup.tokens.clone());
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
