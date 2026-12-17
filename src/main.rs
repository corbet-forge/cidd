use anyhow::{Context, Result};
use cidd::check;
use cidd::cloudflare::{Cloudflare, Provider};
use cidd::decl::Target;
use cidd::deliver::{self, DeliverRequest, Dependencies, RollbackRequest, RunResult};
use cidd::secret::Secret;
use cidf::http::{Client, Http};
use cidf::{Api, RepoId, Token};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;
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
    /// Roll a target back to its previous deployment by hand.
    Rollback(RollbackArgs),
    /// Check declarations in a repository checkout without a credential or provider network.
    Check(CheckArgs),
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
    /// Directory holding credential files named by the declaration.
    #[arg(long)]
    credentials_dir: PathBuf,
    /// Directory holding the per-target lock file.
    #[arg(long)]
    state_dir: PathBuf,
    /// File holding the forge token.
    #[arg(long)]
    forge_token_file: PathBuf,
}

#[derive(Args)]
struct DeliverArgs {
    #[command(flatten)]
    common: CommonArgs,
    /// Path to a pinned wrangler executable.
    #[arg(long)]
    wrangler: PathBuf,
    /// Upload and stop without staging, verifying, promoting or writing a journal.
    #[arg(long)]
    dry_run: bool,
    /// Build journal SHA256SUMS expected from the operator's build.
    #[arg(long)]
    expect_sums: Option<PathBuf>,
}

#[derive(Args)]
struct RollbackArgs {
    #[command(flatten)]
    common: CommonArgs,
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
    }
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

fn connect(common: &CommonArgs) -> Result<ForgeSetup> {
    let repo = RepoId::parse(&common.repo)
        .with_context(|| format!("cannot read repository {:?}", common.repo))?;
    let token = Secret::from_file(&common.forge_token_file)
        .with_context(|| "cannot read the forge token")?;
    let http: Arc<dyn Http> = Arc::new(Client::new(
        concat!("cidd/", env!("CARGO_PKG_VERSION")),
        Duration::from_secs(60),
    ));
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
) -> impl FnOnce(&Target) -> cidd::Result<Box<dyn Provider>> {
    move |target: &Target| {
        let credential = Secret::from_file(credentials_dir.join(&target.credential))?;
        Ok(Box::new(Cloudflare::new(http.clone(), credential)))
    }
}

fn run_deliver(args: DeliverArgs) -> Result<ExitCode> {
    let common = args.common;
    let setup = connect(&common)?;
    let request = DeliverRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        wrangler: args.wrangler,
        credentials_dir: common.credentials_dir.clone(),
        state_dir: common.state_dir,
        dry_run: args.dry_run,
        expect_sums: args.expect_sums,
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        http: setup.http.as_ref(),
    };
    let make_provider = provider_factory(common.credentials_dir, setup.http.clone());
    let result = deliver::deliver(&request, &deps, make_provider, &|delay: Duration| {
        std::thread::sleep(delay)
    })?;
    finish(result)
}

fn run_rollback(args: RollbackArgs) -> Result<ExitCode> {
    let common = args.common;
    let setup = connect(&common)?;
    let request = RollbackRequest {
        repo: setup.repo.clone(),
        commit: common.commit,
        target: common.target,
        run: common.run,
        credentials_dir: common.credentials_dir.clone(),
        state_dir: common.state_dir,
    };
    let deps = Dependencies {
        api: setup.api.as_ref(),
        http: setup.http.as_ref(),
    };
    let make_provider = provider_factory(common.credentials_dir, setup.http.clone());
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
