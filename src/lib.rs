//! Grant a Roblox universe permission to use assets by id.
//!
//! One Open Cloud call does it, `PATCH asset-permissions-api/v1/assets/permissions`,
//! sent in batches of [`BATCH_SIZE`] since Roblox refuses more in one request.
//!
//! Three things about that call shape everything here:
//!
//! - **A grant cannot be revoked.** Roblox's documentation says so, and
//!   there is no call to take one back. So the tool asks before sending,
//!   refuses when there is nobody to ask, and `--dry-run` shows the plan
//!   without a request.
//! - **A 200 is not a success.** Roblox answers 200 to a batch where some
//!   assets failed, and lists those in `errors`. Every asset's outcome is
//!   read from the body, never from the status.
//! - **A grant is idempotent.** Sending one again answers the same 200, so a
//!   run stopped halfway is finished by running the same command again, and a
//!   request whose answer was lost is safe to retry.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use clap::{ArgGroup, Parser};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use rbx_core::api::{api_status, execute_with_retry_policy, ApiBase, ApiError, RetryPolicy};
use rbx_core::env::GlobalFlags;
use rbx_core::output::{OutputFormat, SCHEMA_VERSION};

#[derive(Parser)]
#[command(
    name = "rbx-grant",
    version,
    about = "Grant a Roblox universe permission to use assets",
    long_about = "Grant a Roblox universe permission to use assets by id, such as audio or \
                  video owned by another account or group. A grant cannot be revoked, so \
                  the tool asks before sending; --yes skips the question and --dry-run \
                  shows the plan without sending anything."
)]
#[command(group(ArgGroup::new("target").required(true).args(["universe_id", "env"])))]
pub struct Cli {
    /// Asset ids to grant.
    pub ids: Vec<u64>,

    /// Read additional asset ids from a file: separated by whitespace, commas
    /// or newlines, with `#` starting a comment that runs to the end of the
    /// line.
    ///
    /// Without ids or `--file`, they are read from `rbxgrant.toml` in the
    /// current directory.
    #[arg(short = 'f', long)]
    pub file: Option<PathBuf>,

    /// The universe that gets the grant, by id.
    #[arg(long = "universe-id", visible_alias = "universe", value_name = "ID")]
    pub universe_id: Option<u64>,

    /// The env in `rbxplace.toml` whose universe gets the grant.
    #[arg(long, short = 'e')]
    pub env: Option<String>,

    /// Path to `rbxplace.toml`. Only used with `--env`.
    #[arg(long, default_value = rbx_core::places::PLACES_FILE)]
    pub places: PathBuf,

    /// Grant the assets alone, not the assets they depend on.
    #[arg(long)]
    pub no_dependencies: bool,

    /// Grant without asking first.
    ///
    /// A run that cannot ask (no terminal, or `--json`) refuses without it.
    #[arg(short = 'y', long)]
    pub yes: bool,

    /// Resolve the ids and the universe, print the plan, and send nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Print one JSON document on stdout instead of the lines for reading.
    ///
    /// Notes and warnings stay on stderr. A run with `--json` cannot ask, so
    /// it needs `--yes` or `--dry-run`.
    #[arg(long)]
    pub json: bool,

    /// Open Cloud API key, with the `asset-permissions:write` scope.
    ///
    /// It has to be a user's key, not a group's: see the README.
    // `hide_env_values` is not cosmetic: without it clap prints
    // `[env: RBX_API_KEY=<the actual key>]` in `--help`, so a key leaks into any
    // pasted output, CI log or screenshot of the help page.
    #[arg(long, short = 'a', env = "RBX_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
}

/// Hand-written rather than derived, because the derive prints the API key in
/// full. The struct is taken apart field by field, with no `..`, so a field
/// added to it does not compile here until somebody decides how it is shown.
impl fmt::Debug for Cli {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            ids,
            file,
            universe_id,
            env,
            places,
            no_dependencies,
            yes,
            dry_run,
            json,
            api_key,
        } = self;
        f.debug_struct("Cli")
            .field("ids", ids)
            .field("file", file)
            .field("universe_id", universe_id)
            .field("env", env)
            .field("places", places)
            .field("no_dependencies", no_dependencies)
            .field("yes", yes)
            .field("dry_run", dry_run)
            .field("json", json)
            .field(
                "api_key",
                &format_args!(
                    "{}",
                    if api_key.is_some() {
                        "Some(<redacted>)"
                    } else {
                        "None"
                    }
                ),
            )
            .finish()
    }
}

/// The file the ids come from when none are given on the command line.
pub const CONFIG_FILE: &str = "rbxgrant.toml";

/// The most assets Roblox takes in one request. One more is refused with a
/// 400: "Maximum 50 assets in one batch request."
pub const BATCH_SIZE: usize = 50;

/// The scope the call needs.
const SCOPE: &str = "asset-permissions:write";

const GRANT_PATH: &str = "/asset-permissions-api/v1/assets/permissions";

/// Who can grant, said wherever a refusal may come from not knowing it.
const KEY_RULE: &str = "The key has to be a user's API key (one created by a user account, \
                        not a group), and that user needs rights on the assets and edit access \
                        to the universe, personally or through a group role. A game's own \
                        deploy key is usually the wrong key.";

/// How many ids the question lists before it counts the rest.
const LISTED_IDS: usize = 20;

/// Said whenever an asset was not granted.
const RERUN_IS_SAFE: &str = "The assets granted so far stay granted, and running the same \
                             command again is safe: a grant already in place is accepted again \
                             without change.";

pub async fn run(cli: Cli) -> Result<()> {
    let format = OutputFormat::from_json_flag(cli.json);
    match prepare_and_send(cli, format).await {
        Ok(Finished::DryRun(plan)) => {
            if format.is_json() {
                rbx_core::output::emit(&Document::planned(&plan))?;
            } else {
                println!(
                    "\n{} nothing was sent. Without --dry-run, the tool asks before granting.",
                    "Dry run:".bold()
                );
            }
            Ok(())
        }
        Ok(Finished::Sent(plan, report)) => {
            if format.is_json() {
                rbx_core::output::emit(&Document::done(&plan, &report))?;
            } else {
                report.print();
            }
            report.verdict()
        }
        // A run that stops before sending (no ids, no target, no key, nobody
        // to ask) still writes its one document under --json, so a script
        // reads the reason from stdout like any other outcome.
        Err(error) => {
            if format.is_json() {
                rbx_core::output::emit(&Stopped {
                    schema_version: SCHEMA_VERSION,
                    error: format!("{error:#}"),
                })?;
            }
            Err(error)
        }
    }
}

/// How a run that got as far as a plan ended.
#[derive(Debug)]
enum Finished {
    DryRun(Plan),
    Sent(Plan, Report),
}

/// Everything up to the answers: the ids, the target, the key, the question,
/// and the requests. An error here means nothing was sent.
async fn prepare_and_send(cli: Cli, format: OutputFormat) -> Result<Finished> {
    let gathered = gather_ids(&cli.ids, cli.file.as_deref(), Path::new(CONFIG_FILE))?;
    let described = gathered.describe();

    let target = GlobalFlags {
        env: cli.env.clone(),
        places: cli.places.clone(),
        universe_id: cli.universe_id,
        ..GlobalFlags::default()
    };
    let plan = Plan {
        universe_id: target.single_universe()?,
        env: cli.env.clone(),
        ids: gathered.ids,
        dependencies: !cli.no_dependencies,
    };

    // Checked before the question, so nobody confirms a grant that then
    // fails for want of a key. A dry run sends nothing and needs none.
    // An empty or blank value is no key: `RBX_API_KEY=` set without a value
    // is refused here rather than sent as an empty header.
    let api_key = rbx_core::api::present_api_key(cli.api_key.as_deref());
    if !cli.dry_run && api_key.is_none() {
        bail!(
            "an Open Cloud API key is required. Pass --api-key or set RBX_API_KEY, with a \
             user's API key (one created by a user account, not a group) that carries the \
             `{SCOPE}` scope."
        );
    }

    format.note(described);
    format.note(plan.headline());
    if cli.dry_run && !format.is_json() {
        for id in &plan.ids {
            println!("  {id}");
        }
    }

    let ctx = Ctx {
        client: rbx_core::api::build_client(),
        base: ApiBase::default(),
        // Empty only on a dry run, which returns before any request.
        api_key: api_key.unwrap_or_default().to_string(),
        retry: RetryPolicy::default(),
    };
    let mode = Mode {
        dry_run: cli.dry_run,
        yes: cli.yes,
        may_prompt: format.may_prompt(),
    };
    let ask = |prompt: &str| rbx_core::confirm::confirm_always(prompt, false);

    Ok(match carry_out(&ctx, &plan, mode, ask).await? {
        None => Finished::DryRun(plan),
        Some(report) => Finished::Sent(plan, report),
    })
}

/// What a run will do: which assets, to which universe.
#[derive(Debug, Clone)]
struct Plan {
    universe_id: u64,
    /// The env `--env` named, for the lines a person reads.
    env: Option<String>,
    /// In the order given, without duplicates.
    ids: Vec<u64>,
    /// `grantToDependencies`.
    dependencies: bool,
}

impl Plan {
    /// The universe as the output names it.
    fn target(&self) -> String {
        match &self.env {
            Some(env) => format!("universe {} (env {env})", self.universe_id),
            None => format!("universe {}", self.universe_id),
        }
    }

    fn requests(&self) -> usize {
        self.ids.len().div_ceil(BATCH_SIZE)
    }

    fn headline(&self) -> String {
        let with = if self.dependencies {
            "with their dependencies"
        } else {
            "without their dependencies"
        };
        let requests = match self.requests() {
            1 => "1 request".to_string(),
            n => format!("{n} requests"),
        };
        format!(
            "Plan: grant {} permission to use {} asset(s), {with}, in {requests}.",
            self.target(),
            self.ids.len()
        )
    }

    /// The ids as the question shows them: the first [`LISTED_IDS`], then a
    /// count of the rest, so a long list does not push the question off the
    /// screen.
    fn listing(&self) -> String {
        let mut lines: Vec<String> = self
            .ids
            .iter()
            .take(LISTED_IDS)
            .map(|id| format!("  {id}"))
            .collect();
        if self.ids.len() > LISTED_IDS {
            lines.push(format!("  ... and {} more", self.ids.len() - LISTED_IDS));
        }
        lines.join("\n")
    }

    /// The question asked before sending: the count, the target, and that
    /// there is no going back.
    fn prompt(&self) -> String {
        format!(
            "Grant {} permission to use {} asset(s)? A grant cannot be revoked.",
            self.target(),
            self.ids.len()
        )
    }
}

/// How a run that is not a dry run gets permission to send.
#[derive(Debug, Clone, Copy)]
struct Mode {
    dry_run: bool,
    yes: bool,
    /// Whether there is somebody to ask: a terminal, and no `--json`.
    may_prompt: bool,
}

/// Ask, then grant. `None` for a dry run, which sends nothing.
///
/// `ask` is the question, a seam so a test can stand in for the terminal.
async fn carry_out(
    ctx: &Ctx,
    plan: &Plan,
    mode: Mode,
    ask: impl FnOnce(&str) -> Result<()>,
) -> Result<Option<Report>> {
    if mode.dry_run {
        return Ok(None);
    }
    if !mode.yes {
        if !mode.may_prompt {
            bail!(
                "refusing to grant without a confirmation: a grant cannot be revoked, and this \
                 run has nobody to ask (no terminal, or --json). Pass --yes to grant without \
                 asking, or --dry-run to see the plan."
            );
        }
        println!("{}", plan.listing());
        ask(&plan.prompt())?;
    }
    Ok(Some(grant_all(ctx, plan).await))
}

/// Where the ids came from, and how many repeats were dropped.
#[derive(Debug)]
struct Gathered {
    ids: Vec<u64>,
    from: &'static str,
    duplicates: usize,
}

impl Gathered {
    fn describe(&self) -> String {
        let mut line = format!("{} asset id(s) from {}", self.ids.len(), self.from);
        match self.duplicates {
            0 => {}
            1 => line.push_str(", 1 duplicate dropped"),
            n => line.push_str(&format!(", {n} duplicates dropped")),
        }
        line.push('.');
        line
    }
}

/// The ids to grant: the command line's and `--file`'s together, or, when
/// neither gives any, `rbxgrant.toml`'s. Repeats are dropped and the first
/// occurrence keeps its place.
///
/// The file is a fallback and never added to ids given explicitly: an id typed
/// on the command line is a request for that id, not for it and a project's
/// whole list.
fn gather_ids(given: &[u64], file: Option<&Path>, config: &Path) -> Result<Gathered> {
    let (all, from) = if !given.is_empty() || file.is_some() {
        let mut all = given.to_vec();
        if let Some(path) = file {
            all.extend(read_ids_file(path)?);
        }
        let from = match (given.is_empty(), file.is_some()) {
            (false, false) => "the command line",
            (true, _) => "--file",
            (false, true) => "the command line and --file",
        };
        (all, from)
    } else {
        match read_config(config)? {
            Some(all) => (all, CONFIG_FILE),
            None => (Vec::new(), "nowhere"),
        }
    };
    if all.is_empty() {
        if let Some(path) = file {
            bail!(
                "{} has no asset ids: only comments or blank lines. Add ids to it, or pass \
                 them on the command line.",
                path.display()
            );
        }
        bail!(
            "No asset ids given. Pass ids, --file <path>, or list them in {CONFIG_FILE} as \
             `assets = [...]`."
        );
    }
    let mut seen = HashSet::new();
    let ids: Vec<u64> = all.iter().copied().filter(|id| seen.insert(*id)).collect();
    Ok(Gathered {
        duplicates: all.len() - ids.len(),
        ids,
        from,
    })
}

/// `rbxgrant.toml`, when there is one.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    assets: Vec<u64>,
}

/// The ids in `rbxgrant.toml`, or `None` when the file is not there.
///
/// An unknown key is refused rather than ignored, so `asset = [...]` is a
/// typo reported instead of a run with no ids.
fn read_config(path: &Path) -> Result<Option<Vec<u64>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("reading {}", path.display()));
        }
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let config: Config =
        toml::from_str(text).with_context(|| format!("reading {}", path.display()))?;
    Ok(Some(config.assets))
}

fn read_ids_file(path: &Path) -> Result<Vec<u64>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_ids(&text).with_context(|| format!("reading ids from {}", path.display()))
}

/// The ids in an ids file: separated by whitespace, commas or newlines, with
/// `#` opening a comment that runs to the end of its line.
///
/// The comment is cut off per line before anything is split, so the words of
/// `# music for the lobby` are not read as ids.
fn parse_ids(text: &str) -> Result<Vec<u64>> {
    // A file saved as "UTF-8 with BOM" (Notepad does it) starts with one, and
    // it would otherwise be read as part of the first id.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut ids = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let code = line.split_once('#').map_or(line, |(code, _comment)| code);
        for token in code.split(|c: char| c.is_whitespace() || c == ',') {
            if token.is_empty() {
                continue;
            }
            let id: u64 = token
                .parse()
                .with_context(|| format!("invalid asset id on line {}: '{token}'", number + 1))?;
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Everything a request needs.
struct Ctx {
    client: reqwest::Client,
    /// `apis.roblox.com`, injectable so the requests can run against a mock.
    base: ApiBase,
    api_key: String,
    retry: RetryPolicy,
}

/// Hand-written so the key is never printed.
impl fmt::Debug for Ctx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ctx")
            .field("base", &self.base)
            .field("api_key", &"<redacted>")
            .field("retry", &self.retry)
            .finish_non_exhaustive()
    }
}

/// What became of one asset.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    /// Listed in `successAssetIds`.
    Granted,
    /// Listed in `errors`, with Roblox's code, shown as Roblox spells it.
    Refused {
        code: String,
        message: Option<String>,
    },
    /// In a batch whose answer listed it nowhere.
    Unreported,
    /// In the batch whose request failed: refused as a whole, or no answer.
    RequestFailed,
    /// In a batch after the one that failed, which the run did not send.
    NotSent,
}

impl Outcome {
    fn status(&self) -> &'static str {
        match self {
            Outcome::Granted => "granted",
            Outcome::Refused { .. } => "refused",
            Outcome::Unreported => "unreported",
            Outcome::RequestFailed => "request_failed",
            Outcome::NotSent => "not_sent",
        }
    }
}

/// A plain explanation for the codes somebody has measured. Any other code is
/// shown as Roblox sent it, with no guess at its meaning.
fn explain(code: &str) -> Option<&'static str> {
    match code {
        "AssetNotFound" => Some("Roblox found no asset with this id"),
        _ => None,
    }
}

/// An error inside a 200 that is not about an asset of its request.
///
/// With `grantToDependencies` on, an asset the request did not name can only
/// be one Roblox reached on its own: a dependency, most likely, though nobody
/// has measured that answer yet. An error that names no asset at all is kept
/// too. Either way the run fails: an asset reported granted may not work
/// without what failed here.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OtherError {
    /// The asset it names, which the request did not; `None` when it names
    /// none.
    asset_id: Option<u64>,
    code: String,
    message: Option<String>,
}

impl OtherError {
    fn kind(&self) -> &'static str {
        match self.asset_id {
            Some(_) => "other_asset",
            None => "no_asset",
        }
    }
}

/// A code with its explanation and Roblox's own text, as a line shows it.
fn told(code: &str, message: Option<&str>) -> String {
    let mut line = code.to_string();
    if let Some(plain) = explain(code) {
        line.push_str(&format!(": {plain}"));
    }
    if let Some(message) = message {
        line.push_str(&format!(" (Roblox: {message})"));
    }
    line
}

/// Every asset's outcome, in the order of the plan, the errors that were
/// about no asset of the plan, and the failure that stopped the run, if one
/// did.
#[derive(Debug)]
struct Report {
    outcomes: Vec<(u64, Outcome)>,
    others: Vec<OtherError>,
    stopped: Option<anyhow::Error>,
}

impl Report {
    fn count(&self, status: &str) -> usize {
        self.outcomes
            .iter()
            .filter(|(_, outcome)| outcome.status() == status)
            .count()
    }

    fn not_granted(&self) -> usize {
        self.outcomes.len() - self.count("granted")
    }

    fn print(&self) {
        for (id, outcome) in &self.outcomes {
            match outcome {
                Outcome::Granted => println!("  {} {id} granted", "✓".green()),
                Outcome::Refused { code, message } => {
                    println!("  {} {id} {}", "✗".red(), told(code, message.as_deref()));
                }
                Outcome::Unreported => println!(
                    "  {} {id}: Roblox's answer did not mention this asset",
                    "?".yellow()
                ),
                Outcome::RequestFailed => {
                    println!("  {} {id}: its request failed (below)", "✗".red())
                }
                Outcome::NotSent => println!("  {} {id}: not sent", "-".dimmed()),
            }
        }
        for other in &self.others {
            let said = told(&other.code, other.message.as_deref());
            match other.asset_id {
                Some(id) => println!(
                    "  {} {id} {said}, an asset the request did not name (a dependency, most \
                     likely)",
                    "✗".red()
                ),
                None => println!("  {} an error about no asset: {said}", "✗".red()),
            }
        }
        if let Some(error) = &self.stopped {
            // `{:#}`: the whole chain on one line.
            println!("\n{} {error:#}", "Request failed:".red().bold());
        }

        let mut summary = format!("{} granted", self.count("granted"));
        for (status, label) in [
            ("refused", "refused"),
            ("unreported", "unreported"),
            ("request_failed", "in the failed request"),
            ("not_sent", "not sent"),
        ] {
            let n = self.count(status);
            if n > 0 {
                summary.push_str(&format!(", {n} {label}"));
            }
        }
        if !self.others.is_empty() {
            summary.push_str(&format!(", {} other error(s)", self.others.len()));
        }
        println!("\n{} {summary}", "Done:".bold());

        let refused_otherwise = self
            .outcomes
            .iter()
            .any(|(_, outcome)| {
                matches!(outcome, Outcome::Refused { code, .. } if explain(code).is_none())
            })
            || self
                .others
                .iter()
                .any(|other| explain(&other.code).is_none());
        if refused_otherwise {
            println!("{KEY_RULE}");
        }
    }

    /// The run's exit: an error when any asset was not granted, or when
    /// Roblox reported an error about an asset outside the plan.
    fn verdict(&self) -> Result<()> {
        let mut said = Vec::new();
        match self.not_granted() {
            0 => {}
            n => said.push(format!("{n} asset(s) not granted.")),
        }
        match self.others.len() {
            0 => {}
            n => said.push(format!(
                "Roblox reported {n} error(s) about assets the request did not name (a \
                 dependency, most likely) or about no asset."
            )),
        }
        if said.is_empty() {
            return Ok(());
        }
        bail!("{} {RERUN_IS_SAFE}", said.join(" "))
    }
}

/// Grant every id of the plan, one batch after another. A failed request
/// stops the run: the next one would almost always fail the same way (a key
/// without the scope, a Roblox outage), and the assets already granted are
/// reported as such.
async fn grant_all(ctx: &Ctx, plan: &Plan) -> Report {
    let mut outcomes = Vec::with_capacity(plan.ids.len());
    let mut others = Vec::new();
    let mut stopped = None;
    for batch in plan.ids.chunks(BATCH_SIZE) {
        if stopped.is_some() {
            outcomes.extend(batch.iter().map(|id| (*id, Outcome::NotSent)));
            continue;
        }
        match grant_batch(ctx, plan.universe_id, batch, plan.dependencies).await {
            Ok(answer) => {
                outcomes.extend(answer.outcomes);
                others.extend(answer.others);
            }
            Err(error) => {
                outcomes.extend(batch.iter().map(|id| (*id, Outcome::RequestFailed)));
                stopped = Some(error);
            }
        }
    }
    Report {
        outcomes,
        others,
        stopped,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GrantRequest {
    subject_type: &'static str,
    /// A string in the body Roblox documents, unlike the asset ids.
    subject_id: String,
    action: &'static str,
    requests: Vec<AssetRequest>,
    enable_deep_access_check: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AssetRequest {
    asset_id: u64,
    grant_to_dependencies: bool,
}

/// One request for at most [`BATCH_SIZE`] ids, and what Roblox said of each.
///
/// The request is a grant that changes nothing when it is already in place,
/// so a 429, a 5xx, a timeout or a failed connection is sent again, as the
/// retry layer does for any request safe to repeat.
async fn grant_batch(
    ctx: &Ctx,
    universe_id: u64,
    ids: &[u64],
    dependencies: bool,
) -> Result<Answer> {
    let body = GrantRequest {
        subject_type: "Universe",
        subject_id: universe_id.to_string(),
        action: "Use",
        requests: ids
            .iter()
            .map(|id| AssetRequest {
                asset_id: *id,
                grant_to_dependencies: dependencies,
            })
            .collect(),
        enable_deep_access_check: true,
    };
    let url = ctx.base.join(GRANT_PATH);
    let response = execute_with_retry_policy(
        || async {
            Ok(ctx
                .client
                .patch(&url)
                .header("x-api-key", &ctx.api_key)
                .json(&body)
                .send()
                .await?)
        },
        &ctx.retry,
    )
    .await
    .map_err(refusal)?;
    let text = response
        .text()
        .await
        .context("reading Roblox's answer to the grant")?;
    read_answer(&text, ids)
}

/// What one 200 said: each sent id's outcome, in the order sent, and the
/// errors about anything else.
#[derive(Debug)]
struct Answer {
    outcomes: Vec<(u64, Outcome)>,
    others: Vec<OtherError>,
}

/// Each sent id's outcome, read from a 200's body.
///
/// The status says only that the request was understood: an asset Roblox
/// could not grant is listed in `errors` under the same 200. An error is never
/// dropped: one about an asset the request did not name, or about no asset,
/// is kept as an [`OtherError`].
fn read_answer(text: &str, sent: &[u64]) -> Result<Answer> {
    let answer: Value = serde_json::from_str(text).with_context(|| {
        format!(
            "Roblox answered the grant with a body this tool cannot read, so some assets may \
             have been granted: {}",
            shown_body(text)
        )
    })?;
    let granted: HashSet<u64> = answer
        .get("successAssetIds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(as_id)
        .collect();
    let mut refused = std::collections::HashMap::new();
    let mut others = Vec::new();
    for error in answer
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let code = match error.get("code") {
            Some(Value::String(code)) => code.clone(),
            Some(other) => other.to_string(),
            None => "no code".to_string(),
        };
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .filter(|message| !message.is_empty())
            .map(str::to_string);
        let asset_id = error.get("assetId").and_then(as_id);
        match asset_id {
            Some(id) if sent.contains(&id) && !refused.contains_key(&id) => {
                refused.insert(id, Outcome::Refused { code, message });
            }
            Some(id) if sent.contains(&id) => {}
            _ => others.push(OtherError {
                asset_id,
                code,
                message,
            }),
        }
    }
    let outcomes = sent
        .iter()
        .map(|id| {
            let outcome = if granted.contains(id) {
                Outcome::Granted
            } else {
                refused.remove(id).unwrap_or(Outcome::Unreported)
            };
            (*id, outcome)
        })
        .collect();
    Ok(Answer { outcomes, others })
}

/// An id as Roblox may write it: a number, or a number in a string.
fn as_id(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
}

/// A refused request, told as Roblox's sentence and what to do about it.
fn refusal(error: anyhow::Error) -> anyhow::Error {
    let Some(status) = api_status(&error) else {
        return error;
    };
    let body = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ApiError>())
        .map(ApiError::body)
        .unwrap_or_default();
    // Without its closing full stop, so the advice after it reads as the next
    // sentence.
    let said = format!(
        "Roblox answered {status}: {}",
        shown_body(body).trim_end_matches('.')
    );
    match status.as_u16() {
        403 => anyhow::anyhow!(
            "{said}. The key needs the `{SCOPE}` scope. A 403 can also come from an IP \
             restriction on the key, or from a user with no access to the universe. {KEY_RULE}"
        ),
        401 => anyhow::anyhow!(
            "{said}. The key was not accepted: check that it is whole, not expired, and allowed \
             from this IP address."
        ),
        _ => {
            // The retry layer's own sentence, a wait too long to sit out, stays
            // on top when it said one.
            let retry_said = (error.chain().count() > 1).then(|| error.to_string());
            match retry_said {
                Some(retry) => {
                    anyhow::anyhow!("{}. {said}.", retry.trim_end_matches(['.', ' ']))
                }
                None => anyhow::anyhow!("{said}."),
            }
        }
    }
}

/// How much of a body is shown, in characters.
const SHOWN_BODY_CHARS: usize = 300;

/// A body as an error shows it: Roblox's own code and message when the body
/// is one of its error shapes, otherwise the text on one line, cut short.
///
/// Two shapes are measured on this endpoint: `{"errors":[{"code":0,"message":
/// "..."}]}` for a 403 and `{"error":{"code":"InvalidRequest","message":"..."}}`
/// for a 400.
fn shown_body(body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        for error in [value.pointer("/errors/0"), value.get("error"), Some(&value)]
            .into_iter()
            .flatten()
        {
            let Some(message) = error.get("message").and_then(Value::as_str) else {
                continue;
            };
            return match error.get("code").and_then(Value::as_str) {
                Some(code) => format!("{code}: {message}"),
                None => message.to_string(),
            };
        }
    }
    let one_line = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.is_empty() {
        return "no body".to_string();
    }
    if one_line.chars().count() <= SHOWN_BODY_CHARS {
        return one_line;
    }
    let cut: String = one_line.chars().take(SHOWN_BODY_CHARS).collect();
    format!("{cut}...")
}

/// The `--json` document: one per run, dry run or not.
///
/// Ids are strings, as in the other rbx-forge documents: a universe or asset
/// id can outgrow what a JavaScript number holds exactly. Optional fields are
/// left out rather than written as `null`.
#[derive(Debug, Serialize)]
struct Document {
    schema_version: u32,
    universe_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    env: Option<String>,
    grant_to_dependencies: bool,
    dry_run: bool,
    assets: Vec<AssetEntry>,
    /// Errors Roblox reported about assets the request did not name, or
    /// about no asset.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_errors: Vec<OtherEntry>,
    granted: usize,
    not_granted: usize,
    /// The failure that stopped the run, when one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// The document of a run that stopped before it had a plan to send: no ids,
/// no target, no key, or nobody to ask.
#[derive(Debug, Serialize)]
struct Stopped {
    schema_version: u32,
    error: String,
}

#[derive(Debug, Serialize)]
struct AssetEntry {
    asset_id: String,
    /// `planned` on a dry run; otherwise `granted`, `refused`, `unreported`,
    /// `request_failed` or `not_sent`.
    status: &'static str,
    #[serde(flatten)]
    error: Option<ErrorFields>,
}

/// A code, Roblox's own text kept apart from this tool's explanation.
#[derive(Debug, Serialize)]
struct ErrorFields {
    code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    roblox_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

impl ErrorFields {
    fn new(code: &str, message: Option<&str>) -> Self {
        Self {
            code: code.to_string(),
            roblox_message: message.map(str::to_string),
            hint: explain(code),
        }
    }
}

#[derive(Debug, Serialize)]
struct OtherEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    asset_id: Option<String>,
    /// `other_asset` for an asset the request did not name, `no_asset` for
    /// an error that names none.
    kind: &'static str,
    #[serde(flatten)]
    error: ErrorFields,
}

impl Document {
    fn base(plan: &Plan, dry_run: bool, assets: Vec<AssetEntry>) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            universe_id: plan.universe_id.to_string(),
            env: plan.env.clone(),
            grant_to_dependencies: plan.dependencies,
            dry_run,
            assets,
            other_errors: Vec::new(),
            granted: 0,
            not_granted: 0,
            error: None,
        }
    }

    fn planned(plan: &Plan) -> Self {
        let assets = plan
            .ids
            .iter()
            .map(|id| AssetEntry {
                asset_id: id.to_string(),
                status: "planned",
                error: None,
            })
            .collect();
        Self::base(plan, true, assets)
    }

    fn done(plan: &Plan, report: &Report) -> Self {
        let assets = report
            .outcomes
            .iter()
            .map(|(id, outcome)| AssetEntry {
                asset_id: id.to_string(),
                status: outcome.status(),
                error: match outcome {
                    Outcome::Refused { code, message } => {
                        Some(ErrorFields::new(code, message.as_deref()))
                    }
                    _ => None,
                },
            })
            .collect();
        let other_errors = report
            .others
            .iter()
            .map(|other| OtherEntry {
                asset_id: other.asset_id.map(|id| id.to_string()),
                kind: other.kind(),
                error: ErrorFields::new(&other.code, other.message.as_deref()),
            })
            .collect();
        Self {
            other_errors,
            granted: report.count("granted"),
            not_granted: report.not_granted(),
            error: report.stopped.as_ref().map(|error| format!("{error:#}")),
            ..Self::base(plan, false, assets)
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use clap::CommandFactory;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const KEY: &str = "test-key-aaaaBBBBccccDDDD";
    const UNIVERSE: u64 = 1234567890;

    /// The default number of retries, without the backoff between them.
    const NO_WAIT: RetryPolicy = RetryPolicy {
        max_retries: 3,
        base_backoff_secs: 0,
    };

    fn ctx(server: &MockServer) -> Ctx {
        Ctx {
            client: rbx_core::api::build_client(),
            base: ApiBase::new(server.uri()),
            api_key: KEY.to_string(),
            retry: NO_WAIT,
        }
    }

    fn plan(ids: impl IntoIterator<Item = u64>) -> Plan {
        Plan {
            universe_id: UNIVERSE,
            env: None,
            ids: ids.into_iter().collect(),
            dependencies: true,
        }
    }

    const SEND: Mode = Mode {
        dry_run: false,
        yes: true,
        may_prompt: false,
    };

    fn never_asked(_: &str) -> Result<()> {
        panic!("the question was asked")
    }

    /// Answers every grant as Roblox does: each id granted, except those in
    /// `missing`, which come back as `AssetNotFound` under the same 200.
    struct Roblox {
        missing: Vec<u64>,
    }

    impl wiremock::Respond for Roblox {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let ids = sent_ids(request);
            let (missing, granted): (Vec<u64>, Vec<u64>) =
                ids.into_iter().partition(|id| self.missing.contains(id));
            let errors: Vec<Value> = missing
                .iter()
                .map(|id| serde_json::json!({"assetId": id, "code": "AssetNotFound"}))
                .collect();
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"successAssetIds": granted, "errors": errors}))
        }
    }

    fn sent_ids(request: &Request) -> Vec<u64> {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["assetId"].as_u64().unwrap())
            .collect()
    }

    async fn roblox(missing: &[u64]) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path(GRANT_PATH))
            .and(header("x-api-key", KEY))
            .respond_with(Roblox {
                missing: missing.to_vec(),
            })
            .mount(&server)
            .await;
        server
    }

    async fn grants(server: &MockServer) -> Vec<Request> {
        server.received_requests().await.unwrap()
    }

    #[tokio::test]
    async fn a_grant_sends_the_measured_body_and_reads_the_success() {
        let server = roblox(&[]).await;

        let report = carry_out(&ctx(&server), &plan([11, 22]), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            report.outcomes,
            vec![(11, Outcome::Granted), (22, Outcome::Granted)]
        );
        assert!(report.verdict().is_ok());
        let [request] = &grants(&server).await[..] else {
            panic!("one request");
        };
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "subjectType": "Universe",
                "subjectId": UNIVERSE.to_string(),
                "action": "Use",
                "requests": [
                    {"assetId": 11, "grantToDependencies": true},
                    {"assetId": 22, "grantToDependencies": true},
                ],
                "enableDeepAccessCheck": true,
            })
        );
    }

    #[tokio::test]
    async fn no_dependencies_turns_the_flag_off_for_every_asset() {
        let server = roblox(&[]).await;
        let plan = Plan {
            dependencies: false,
            ..plan([11, 22])
        };

        carry_out(&ctx(&server), &plan, SEND, never_asked)
            .await
            .unwrap();

        let body: Value = serde_json::from_slice(&grants(&server).await[0].body).unwrap();
        for entry in body["requests"].as_array().unwrap() {
            assert_eq!(entry["grantToDependencies"], false);
        }
        assert_eq!(body["enableDeepAccessCheck"], true);
    }

    /// A 200 is not a success: an asset Roblox could not grant is listed in
    /// `errors`, and the run fails on it while the others stay granted.
    #[tokio::test]
    async fn an_asset_error_inside_a_200_fails_that_asset_only() {
        let server = roblox(&[22]).await;

        let report = carry_out(&ctx(&server), &plan([11, 22, 33]), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(
            report.outcomes,
            vec![
                (11, Outcome::Granted),
                (
                    22,
                    Outcome::Refused {
                        code: "AssetNotFound".to_string(),
                        message: None
                    }
                ),
                (33, Outcome::Granted),
            ]
        );
        let error = report.verdict().unwrap_err().to_string();
        assert!(error.contains("1 asset(s) not granted"), "{error}");
        assert!(error.contains("again is safe"), "{error}");
    }

    /// A code nobody measured is kept as Roblox spelled it, a number included,
    /// and an id the answer forgot is not counted as granted.
    #[test]
    fn an_unknown_code_is_kept_verbatim_and_a_missing_id_is_unreported() {
        let answer = r#"{"successAssetIds":["11"],"errors":[
            {"assetId":"22","code":"SomethingNew","message":"said why"},
            {"assetId":33,"code":7}]}"#;

        let answer = read_answer(answer, &[11, 22, 33, 44]).unwrap();

        assert!(answer.others.is_empty());
        assert_eq!(
            answer.outcomes,
            vec![
                (11, Outcome::Granted),
                (
                    22,
                    Outcome::Refused {
                        code: "SomethingNew".to_string(),
                        message: Some("said why".to_string())
                    }
                ),
                (
                    33,
                    Outcome::Refused {
                        code: "7".to_string(),
                        message: None
                    }
                ),
                (44, Outcome::Unreported),
            ]
        );
    }

    #[tokio::test]
    async fn a_403_names_the_scope_and_the_user_key_rule_and_stops() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(
                ResponseTemplate::new(403).set_body_string(
                    r#"{"errors":[{"code":0,"message":"Scope not authorized."}]}"#,
                ),
            )
            .mount(&server)
            .await;

        let ids: Vec<u64> = (1..=120).collect();
        let report = carry_out(&ctx(&server), &plan(ids), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        let error = format!("{:#}", report.stopped.as_ref().unwrap());
        assert!(error.contains("403"), "{error}");
        assert!(error.contains("Scope not authorized."), "{error}");
        assert!(error.contains("asset-permissions:write"), "{error}");
        assert!(error.contains("user's API key"), "{error}");
        assert!(error.contains("IP restriction"), "{error}");
        assert!(!error.contains(KEY), "the key was printed: {error}");
        // A refusal is not retried, and the batches after it are not sent.
        assert_eq!(grants(&server).await.len(), 1);
        assert_eq!(report.count("request_failed"), 50);
        assert_eq!(report.count("not_sent"), 70);
        assert!(report.verdict().is_err());
    }

    /// The 400 a batch over the limit gets, shown with Roblox's own words.
    #[tokio::test]
    async fn a_400_shows_roblox_code_and_message() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(400).set_body_string(
                r#"{"error":{"code":"InvalidRequest","message":"Maximum 50 assets in one batch request."}}"#,
            ))
            .mount(&server)
            .await;

        let error = grant_batch(&ctx(&server), UNIVERSE, &[11], true)
            .await
            .unwrap_err();

        let error = format!("{error:#}");
        assert!(error.contains("400"), "{error}");
        assert!(
            error.contains("InvalidRequest: Maximum 50 assets in one batch request."),
            "{error}"
        );
        assert_eq!(grants(&server).await.len(), 1);
    }

    /// 120 ids are three requests of 50, 50 and 20, so the 400 above never
    /// comes from this tool.
    #[tokio::test]
    async fn ids_go_out_in_batches_of_fifty() {
        let server = roblox(&[]).await;
        let ids: Vec<u64> = (1..=120).collect();

        let report = carry_out(&ctx(&server), &plan(ids.clone()), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        let requests = grants(&server).await;
        let sizes: Vec<usize> = requests.iter().map(|r| sent_ids(r).len()).collect();
        assert_eq!(sizes, vec![50, 50, 20]);
        let sent: Vec<u64> = requests.iter().flat_map(sent_ids).collect();
        assert_eq!(sent, ids);
        assert_eq!(report.count("granted"), 120);
    }

    #[tokio::test]
    async fn a_server_error_is_retried() {
        let server = roblox(&[]).await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;

        let report = carry_out(&ctx(&server), &plan([11]), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(report.outcomes, vec![(11, Outcome::Granted)]);
        assert_eq!(grants(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_rate_limit_that_lasts_is_reported_after_the_retries() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;

        let report = carry_out(&ctx(&server), &plan([11]), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        let error = format!("{:#}", report.stopped.unwrap());
        assert!(error.contains("429"), "{error}");
        assert_eq!(grants(&server).await.len(), 4);
    }

    /// Nobody to ask and no `--yes`: refused, and nothing is sent.
    #[tokio::test]
    async fn a_run_that_cannot_ask_refuses_without_yes() {
        let server = roblox(&[]).await;
        let mode = Mode { yes: false, ..SEND };

        let error = carry_out(&ctx(&server), &plan([11]), mode, never_asked)
            .await
            .unwrap_err()
            .to_string();

        assert!(error.contains("--yes"), "{error}");
        assert!(error.contains("cannot be revoked"), "{error}");
        assert!(grants(&server).await.is_empty());
    }

    /// The question names the count, the universe and the permanence, and a
    /// no sends nothing.
    #[tokio::test]
    async fn the_question_says_what_cannot_be_undone() {
        let server = roblox(&[]).await;
        let mode = Mode {
            yes: false,
            may_prompt: true,
            ..SEND
        };
        let plan = Plan {
            env: Some("prod".to_string()),
            ..plan([11, 22])
        };
        let mut asked = String::new();

        let result = carry_out(&ctx(&server), &plan, mode, |prompt| {
            asked = prompt.to_string();
            bail!("Aborted.")
        })
        .await;

        assert!(result.is_err());
        assert!(asked.contains("2 asset(s)"), "{asked}");
        assert!(
            asked.contains(&format!("universe {UNIVERSE} (env prod)")),
            "{asked}"
        );
        assert!(asked.contains("cannot be revoked"), "{asked}");
        assert!(grants(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_sends_nothing() {
        let server = roblox(&[]).await;
        let mode = Mode {
            dry_run: true,
            yes: false,
            may_prompt: false,
        };

        let report = carry_out(&ctx(&server), &plan([11, 22]), mode, never_asked)
            .await
            .unwrap();

        assert!(report.is_none());
        assert!(grants(&server).await.is_empty());
    }

    #[test]
    fn ids_are_deduplicated_in_their_first_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ids.txt");
        std::fs::write(&file, "# music\n33, 11\n44 # the loud one\n").unwrap();

        let gathered = gather_ids(&[11, 22, 11], Some(&file), &dir.path().join("none")).unwrap();

        assert_eq!(gathered.ids, vec![11, 22, 33, 44]);
        assert_eq!(gathered.duplicates, 2);
        assert_eq!(gathered.from, "the command line and --file");
    }

    #[test]
    fn the_config_is_read_only_when_no_id_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(CONFIG_FILE);
        std::fs::write(
            &config,
            "assets = [\n  1234567890, # lobby music\n  1234567891, # door sound\n  1234567890,\n]\n",
        )
        .unwrap();

        let gathered = gather_ids(&[], None, &config).unwrap();
        assert_eq!(gathered.ids, vec![1234567890, 1234567891]);
        assert_eq!(gathered.from, CONFIG_FILE);
        assert_eq!(gathered.duplicates, 1);

        let explicit = gather_ids(&[42], None, &config).unwrap();
        assert_eq!(explicit.ids, vec![42]);
    }

    #[test]
    fn a_typo_in_the_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join(CONFIG_FILE);
        std::fs::write(&config, "asset = [1]\n").unwrap();

        assert!(gather_ids(&[], None, &config).is_err());
    }

    #[test]
    fn no_ids_anywhere_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let error = gather_ids(&[], None, &dir.path().join(CONFIG_FILE))
            .unwrap_err()
            .to_string();
        assert!(error.contains(CONFIG_FILE), "{error}");
    }

    #[test]
    fn a_word_outside_a_comment_is_refused_with_its_line() {
        let error = parse_ids("11\nhats 22\n").unwrap_err().to_string();
        assert!(error.contains("line 2"), "{error}");
    }

    /// clap checks a command's definition only when it is built, and a clash
    /// panics at that moment: on a user's machine, at the first run.
    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn exactly_one_target_is_required() {
        assert!(Cli::try_parse_from(["rbx-grant", "11"]).is_err());
        assert!(
            Cli::try_parse_from(["rbx-grant", "11", "--universe-id", "1", "--env", "prod"])
                .is_err()
        );
        let cli = Cli::try_parse_from(["rbx-grant", "11", "--universe", "1"]).unwrap();
        assert_eq!(cli.universe_id, Some(1));
        let cli = Cli::try_parse_from(["rbx-grant", "11", "-e", "prod"]).unwrap();
        assert_eq!(cli.env.as_deref(), Some("prod"));
    }

    /// `RBX_API_KEY=` set without a value is no key.
    #[test]
    fn an_empty_or_blank_key_is_no_key() {
        for blank in ["", " ", "\t\n"] {
            assert_eq!(
                rbx_core::api::present_api_key(Some(blank)),
                None,
                "{blank:?}"
            );
        }
    }

    #[test]
    fn the_key_never_shows_in_debug_output() {
        let cli = Cli::try_parse_from(["rbx-grant", "11", "--universe", "1", "-a", KEY]).unwrap();
        let shown = format!("{cli:?}");
        assert!(!shown.contains(KEY), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");

        let server_free = Ctx {
            client: rbx_core::api::build_client(),
            base: ApiBase::default(),
            api_key: KEY.to_string(),
            retry: NO_WAIT,
        };
        assert!(!format!("{server_free:?}").contains(KEY));
    }

    #[test]
    fn the_json_document_carries_the_schema_version_and_string_ids() {
        let plan = plan([11, 22]);
        let report = Report {
            outcomes: vec![
                (11, Outcome::Granted),
                (
                    22,
                    Outcome::Refused {
                        code: "AssetNotFound".to_string(),
                        message: Some("said by Roblox".to_string()),
                    },
                ),
            ],
            others: vec![OtherError {
                asset_id: Some(99),
                code: "SomethingNew".to_string(),
                message: None,
            }],
            stopped: None,
        };

        let document = serde_json::to_value(Document::done(&plan, &report)).unwrap();

        assert_eq!(document["schema_version"], SCHEMA_VERSION);
        assert_eq!(document["universe_id"], UNIVERSE.to_string());
        assert!(document.get("env").is_none());
        assert_eq!(document["assets"][0]["asset_id"], "11");
        assert_eq!(document["assets"][0]["status"], "granted");
        assert!(document["assets"][0].get("code").is_none());
        assert_eq!(document["assets"][1]["code"], "AssetNotFound");
        assert_eq!(document["assets"][1]["roblox_message"], "said by Roblox");
        assert_eq!(
            document["assets"][1]["hint"],
            "Roblox found no asset with this id"
        );
        assert_eq!(document["other_errors"][0]["asset_id"], "99");
        assert_eq!(document["other_errors"][0]["kind"], "other_asset");
        assert_eq!(document["other_errors"][0]["code"], "SomethingNew");
        assert!(document["other_errors"][0].get("hint").is_none());
        assert_eq!(document["granted"], 1);
        assert_eq!(document["not_granted"], 1);

        let planned = serde_json::to_value(Document::planned(&plan)).unwrap();
        assert_eq!(planned["dry_run"], true);
        assert_eq!(planned["assets"][1]["status"], "planned");
        assert!(planned.get("other_errors").is_none());
    }

    /// With dependencies granted along, an error can name an asset the
    /// request did not. It is reported under its own id and fails the run,
    /// even though every asset asked for was granted.
    #[tokio::test]
    async fn an_error_about_an_asset_not_asked_for_fails_the_run() {
        let server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .respond_with(ResponseTemplate::new(200).set_body_string(
                r#"{"successAssetIds":[11],"errors":[{"assetId":99,"code":"SomethingNew"}]}"#,
            ))
            .mount(&server)
            .await;

        let report = carry_out(&ctx(&server), &plan([11]), SEND, never_asked)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(report.outcomes, vec![(11, Outcome::Granted)]);
        assert_eq!(
            report.others,
            vec![OtherError {
                asset_id: Some(99),
                code: "SomethingNew".to_string(),
                message: None,
            }]
        );
        let error = report.verdict().unwrap_err().to_string();
        assert!(error.contains("did not name"), "{error}");
    }

    /// An error that names no asset is kept with Roblox's text, not skipped.
    #[test]
    fn an_error_naming_no_asset_is_kept() {
        let answer = r#"{"successAssetIds":[11],"errors":[{"code":"Odd","message":"why"}]}"#;

        let answer = read_answer(answer, &[11]).unwrap();

        assert_eq!(answer.outcomes, vec![(11, Outcome::Granted)]);
        assert_eq!(
            answer.others,
            vec![OtherError {
                asset_id: None,
                code: "Odd".to_string(),
                message: Some("why".to_string()),
            }]
        );
        assert_eq!(answer.others[0].kind(), "no_asset");
    }

    #[test]
    fn an_ids_file_saved_with_a_bom_is_read() {
        assert_eq!(parse_ids("\u{feff}11, 22\n").unwrap(), vec![11, 22]);
    }

    #[test]
    fn an_ids_file_of_comments_only_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ids.txt");
        std::fs::write(&file, "# nothing yet\n\n").unwrap();

        let error = gather_ids(&[], Some(&file), &dir.path().join(CONFIG_FILE))
            .unwrap_err()
            .to_string();

        assert!(error.contains("has no asset ids"), "{error}");
        assert!(error.contains("ids.txt"), "{error}");
    }

    #[test]
    fn the_question_lists_twenty_ids_and_counts_the_rest() {
        let listing = plan(1..=25).listing();
        let lines: Vec<&str> = listing.lines().collect();
        assert_eq!(lines.len(), 21);
        assert_eq!(lines[0], "  1");
        assert_eq!(lines[19], "  20");
        assert_eq!(lines[20], "  ... and 5 more");

        assert_eq!(plan([7, 8]).listing(), "  7\n  8");
    }

    /// A rate limit too long to wait out keeps the retry layer's sentence
    /// and Roblox's answer as two sentences.
    #[test]
    fn a_long_rate_limit_reads_as_two_sentences() {
        let error = anyhow::Error::new(ApiError::new(reqwest::StatusCode::TOO_MANY_REQUESTS, ""))
            .context("Rate limited, and the limit reopens in 300s.");

        let told = refusal(error).to_string();

        assert!(!told.contains(".:"), "{told}");
        assert!(
            told.starts_with("Rate limited, and the limit reopens in 300s. Roblox answered 429"),
            "{told}"
        );
    }
}
