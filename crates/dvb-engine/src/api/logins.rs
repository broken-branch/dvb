//! Vendor logins inside the unit: `POST /logins/{vendor}` starts a
//! login run (the vendor's own login command in the vendor's unit, as the worker
//! user) and returns the URL and what to do with it; a second call with the run
//! and the code finishes it and reports how it ended. The run and the engine meet
//! in files in the run directory (`dvb_run::login`); no token or code is logged
//! or put in an event.

use crate::AppState;
use crate::engine::Fail;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use dvb_core::api::{LoginCode, LoginStarted, LoginStatus, Logins};
use dvb_core::io::write_handoff;
use dvb_core::launcher::{UnitId, UnitState};
use dvb_core::{RunId, Vendor};
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

/// How long the first call waits for the login command's URL.
const URL_WAIT: Duration = Duration::from_secs(60);
/// How long the second call waits for the login to end.
const RESULT_WAIT: Duration = Duration::from_secs(10);
/// The prompt while the login is still going; a client asks again with an empty
/// code (`dvb login` does).
pub const PENDING: &str = "Still waiting for the login to finish.";

/// `GET /logins`: which vendors are signed in (a login file present and not
/// found expired), which vendors' logins expired, and which vendors a new
/// project's default hires need.
#[utoipa::path(
    get,
    path = "/logins",
    operation_id = "get_logins",
    tag = "logins",
    responses(crate::api::ErrorResponses, (status = 200, description = "Which vendors are logged in and which a new project needs", body = dvb_core::api::Logins))
)]
pub async fn get_logins(State(e): State<AppState>) -> Json<Logins> {
    let [(_, claude), (_, codex)] = logged_in(&e);
    let expired = [Vendor::Claude, Vendor::Codex]
        .into_iter()
        .filter(|v| login_state(&e, *v) == LoginState::Expired)
        .collect();
    let needed = e
        .default_hire_model()
        .map(|m| m.vendor)
        .filter(|v| match v {
            Vendor::Claude | Vendor::Codex => true,
            Vendor::Fake => false,
        })
        .into_iter()
        .collect();
    Json(Logins {
        claude,
        codex,
        expired,
        needed,
    })
}

/// Whether each vendor is signed in: its login file is there and no run has
/// found the login refused since.
pub(super) fn logged_in(e: &AppState) -> [(&'static str, bool); 2] {
    [Vendor::Claude, Vendor::Codex].map(|v| (v.as_str(), login_state(e, v) == LoginState::SignedIn))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoginState {
    Missing,
    SignedIn,
    Expired,
}

/// A vendor's login file, in the folder the vendor's unit mounts as its home
/// (`logins/<vendor>` beside `work`, as in the unit files), is only looked at,
/// never read: it is the worker's. The login is expired when, of the vendor's
/// ended runs that started after the file was last written (all of them when
/// that time is unknown), the one that ended last ended on a refused or expired
/// login; a new login rewrites it. A run that started on an older login says
/// nothing about this one.
fn login_state(e: &AppState, vendor: Vendor) -> LoginState {
    let file = match vendor {
        Vendor::Claude => ".credentials.json",
        Vendor::Codex => "auth.json",
        Vendor::Fake => return LoginState::Missing,
    };
    let root = e.cfg.paths.work.parent().unwrap_or(FsPath::new("."));
    let dir = root.join("logins").join(vendor.as_str());
    // The vendor folders and files are the worker's: a link at either level
    // would have the engine report on a path outside them.
    let meta = std::fs::symlink_metadata(&dir)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .and_then(|_| std::fs::symlink_metadata(dir.join(file)).ok())
        .filter(std::fs::Metadata::is_file);
    let Some(meta) = meta else {
        return LoginState::Missing;
    };
    let written = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .map(dvb_core::Timestamp);
    let proj = e.proj();
    let refused = proj
        .runs
        .values()
        .filter(|r| r.assignment.vendor == vendor && written.is_none_or(|w| r.started_at > w))
        .filter_map(|r| Some((r.ended_at?, r.ended.as_ref()?)))
        .max_by_key(|(at, _)| *at)
        .is_some_and(|(_, why)| crate::dispatch::refused_login(why, vendor).is_some());
    if refused {
        LoginState::Expired
    } else {
        LoginState::SignedIn
    }
}

#[utoipa::path(
    post,
    path = "/logins/{vendor}",
    operation_id = "start_login",
    tag = "logins",
    params(("vendor" = dvb_core::Vendor, Path)),
    request_body(content = Option<dvb_core::api::LoginCode>, description = "Absent: start a login run. With the run and the code: finish it."),
    responses(crate::api::ErrorResponses, (status = 200, description = "Login run started", body = dvb_core::api::LoginStarted))
)]
pub async fn start_login(
    State(e): State<AppState>,
    Path(vendor): Path<Vendor>,
    body: Bytes,
) -> Result<Json<LoginStarted>, Fail> {
    let body = super::optional_body::<LoginCode>(&body)?;
    if vendor == Vendor::Fake {
        return Err(Fail::NotFound("the fake vendor has no login".into()));
    }
    match body {
        None => begin(&e, vendor).await.map(Json),
        Some(code) => finish(&e, vendor, code).await.map(Json),
    }
}

/// Reads `path` once it exists, looking every 100 ms for at most `limit`.
pub(super) async fn poll(path: &FsPath, limit: Duration) -> Option<String> {
    for _ in 0..=(limit.as_millis() / 100) {
        if let Ok(s) = crate::launch::read_run_file(path) {
            return Some(s);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    None
}

/// Starts a run in the vendor's unit that is not recorded as a run: a login run
/// or a usage reading (`api::usage`). `mode` is the variable that selects it in
/// `dvb-run` and `label` stands for the model; `extra` adds variables for files
/// it writes in the run directory first. `dispatch::runs` sweeps these
/// directories by `mode`. The caller chooses `run` so it can own cleanup while
/// the launch is pending.
pub(super) async fn start_unrecorded(
    e: &AppState,
    vendor: Vendor,
    run: &RunId,
    mode: &'static str,
    label: &str,
    extra: impl FnOnce(&FsPath) -> Result<Vec<(&'static str, String)>, Fail>,
) -> Result<PathBuf, Fail> {
    let dir = e.cfg.paths.work.join(run.as_str());
    let io = |what: &str| {
        let what = what.to_owned();
        move |err: std::io::Error| Fail::io(what, err)
    };
    crate::launch::create_shared_dir(&dir).map_err(io("run directory"))?;
    crate::units::mount_target(&dir, vendor).map_err(io("login mount target"))?;
    let mut env = vec![
        ("DVB_RUN_ID", run.to_string()),
        (mode, "1".to_owned()),
        ("DVB_VENDOR", vendor.as_str().to_owned()),
        ("DVB_MODEL", label.to_owned()),
        ("DVB_EFFORT", "medium".to_owned()),
        ("DVB_BASE", String::new()),
        ("DVB_MIRROR", String::new()),
        (
            "DVB_RUN_SOCK",
            e.cfg.paths.run_sock.to_string_lossy().into_owned(),
        ),
    ];
    env.extend(extra(&dir)?);
    let text: String = env.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    crate::launch::write_run_file(&dir.join("env"), text).map_err(io("env"))?;
    e.start_unit(vendor, run)
        .await
        .map_err(|err| Fail::context(format!("starting the {label} run"), err))?;
    Ok(dir)
}

async fn begin(e: &AppState, vendor: Vendor) -> Result<LoginStarted, Fail> {
    // Serialize replacement and start so two callers cannot leave both running.
    let starting = e.login_starting.lock().await;
    stop_older(e, vendor).await?;
    let run = RunId::new(e.new_id());
    let dir = start_unrecorded(e, vendor, &run, "DVB_LOGIN", "login", |_| Ok(Vec::new())).await?;
    drop(starting);

    let Some(started) = poll(&dir.join("login.json"), URL_WAIT).await else {
        // The run ended without a URL, or is still silent.
        let why = poll(&dir.join("login-result"), Duration::from_millis(500))
            .await
            .unwrap_or_else(|| "it printed nothing in time".into());
        end_login(e, vendor, &run, &why).await?;
        return Err(Fail::internal(format!("the login run gave no URL: {why}")));
    };
    let v: serde_json::Value =
        serde_json::from_str(&started).map_err(|err| Fail::context("login.json", err))?;
    Ok(LoginStarted {
        status: LoginStatus::Pending,
        run,
        url: v["url"].as_str().unwrap_or_default().to_owned(),
        prompt: v["prompt"].as_str().unwrap_or_default().to_owned(),
    })
}

async fn finish(e: &AppState, vendor: Vendor, c: LoginCode) -> Result<LoginStarted, Fail> {
    // The id names a directory in `work/`, and nothing beyond it.
    if !c.run.is_ulid() {
        return Err(Fail::NotFound(format!("login run {}", c.run)));
    }
    let dir = e.cfg.paths.work.join(c.run.as_str());
    let started = crate::launch::read_run_file(&dir.join("login.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .filter(|_| {
            // Only a login run of this vendor, not any run's directory.
            is_login(&dir, vendor)
        })
        .ok_or_else(|| Fail::NotFound(format!("login run {}", c.run)))?;
    let url = started["url"].as_str().unwrap_or_default().to_owned();
    let ended = |r: &str| {
        let said = r.trim().trim_start_matches("failed: ").to_owned();
        if r.trim() == "ok" {
            "Logged in.".to_owned()
        } else {
            format!("Login failed: {said}")
        }
    };
    let result_file = dir.join("login-result");
    // A run that has ended has no one left to read a code: reject it.
    if let Ok(r) = crate::launch::read_run_file(&result_file) {
        return Ok(LoginStarted {
            status: result_status(&r),
            run: c.run,
            url,
            prompt: format!(
                "This login run has already ended ({}); start a new one.",
                ended(&r)
            ),
        });
    }
    let (finish_wait, timeout_prompt) = match vendor {
        Vendor::Claude => (
            Duration::from_secs(3 * 60),
            "the code was not accepted; run dvb login claude again",
        ),
        Vendor::Codex => (
            dvb_core::caps::LOGIN_OWNER_WAIT,
            "the login did not finish; run dvb login codex again",
        ),
        Vendor::Fake => unreachable!("start_login rejects the fake vendor"),
    };
    let now = e.clock.now();
    let deadline_file = dir.join("login-deadline");
    let deadline = match crate::launch::read_run_file(&deadline_file) {
        Ok(text) => text
            .trim()
            .parse::<i64>()
            .map_err(|err| Fail::context("login deadline", err))?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let deadline = now
                .plus_millis(i64::try_from(finish_wait.as_millis()).unwrap_or(i64::MAX))
                .millis();
            crate::launch::write_run_file(&deadline_file, deadline.to_string())
                .map_err(|err| Fail::io("login deadline", err))?;
            deadline
        }
        Err(err) => return Err(Fail::io("login deadline", err)),
    };
    let remaining = Duration::from_millis(
        u64::try_from(deadline.saturating_sub(now.millis())).unwrap_or_default(),
    );
    let code = c.code.trim();
    let code_file = dir.join("code");
    if !code.is_empty() && !remaining.is_zero() {
        write_handoff(&code_file, code).map_err(|err| Fail::io("code", err))?;
        // The run may have ended between the check and the write. It removes the
        // code after writing its result, and so do we if the result is there now:
        // one of the two sees the other, so no code is left behind.
        if std::fs::symlink_metadata(&result_file).is_ok() {
            let _ = std::fs::remove_file(&code_file);
        }
    }
    let result = poll(&result_file, RESULT_WAIT.min(remaining)).await;
    let result = if result.is_none() && e.clock.now().millis() >= deadline {
        end_login(e, vendor, &c.run, timeout_prompt).await?;
        Some(
            crate::launch::read_run_file(&result_file)
                .map_err(|err| Fail::io("login result", err))?,
        )
    } else {
        result
    };
    let (status, prompt) = match result {
        Some(r) => {
            let _ = std::fs::remove_file(&code_file);
            (result_status(&r), ended(&r))
        }
        None => (LoginStatus::Pending, PENDING.to_owned()),
    };
    Ok(LoginStarted {
        status,
        run: c.run,
        url,
        prompt,
    })
}

fn is_login(dir: &FsPath, vendor: Vendor) -> bool {
    crate::launch::read_run_file(&dir.join("env")).is_ok_and(|env| {
        env.lines().any(|line| line == "DVB_LOGIN=1")
            && env
                .lines()
                .any(|line| line == format!("DVB_VENDOR={}", vendor.as_str()))
    })
}

async fn stop_older(e: &AppState, vendor: Vendor) -> Result<(), Fail> {
    for entry in std::fs::read_dir(&e.cfg.paths.work)
        .map_err(|err| Fail::io("login run directories", err))?
    {
        let entry = entry.map_err(|err| Fail::io("login run directory", err))?;
        if !entry
            .file_type()
            .map_err(|err| Fail::io("login run directory", err))?
            .is_dir()
        {
            continue;
        }
        let run = RunId::new(entry.file_name().to_string_lossy().into_owned());
        if run.is_ulid()
            && is_login(&entry.path(), vendor)
            && e.unit_state(vendor, &run)
                .await
                .map_err(|err| Fail::context("checking the older login run", err))?
                == UnitState::Active
        {
            end_login(
                e,
                vendor,
                &run,
                "a newer login was started; start a new one",
            )
            .await?;
        }
    }
    Ok(())
}

async fn end_login(e: &AppState, vendor: Vendor, run: &RunId, why: &str) -> Result<(), Fail> {
    e.launcher()
        .stop(&UnitId {
            vendor,
            run: run.clone(),
        })
        .await
        .map_err(|err| Fail::context("stopping the login run", err))?;
    let dir = e.cfg.paths.work.join(run.as_str());
    let result_file = dir.join("login-result");
    // Preserve a result the command wrote while its stop was being requested.
    if !result_file
        .try_exists()
        .map_err(|err| Fail::io("login result", err))?
    {
        write_handoff(&result_file, &format!("failed: {why}"))
            .map_err(|err| Fail::io("login result", err))?;
    }
    match std::fs::remove_file(dir.join("code")) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(Fail::io("login code", err)),
    }
}

fn result_status(result: &str) -> LoginStatus {
    if result.trim() == "ok" {
        LoginStatus::LoggedIn
    } else {
        LoginStatus::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Config, Engine};

    #[tokio::test]
    async fn needed_follows_the_first_selected_pool_models_vendor() {
        let model = |id: &str, vendor| dvb_core::PoolModel {
            id: id.into(),
            vendor,
            efforts: vec![],
        };
        let claude = model("claude-sonnet-5-5", Vendor::Claude);
        let codex = model("gpt-6.1-sol", Vendor::Codex);
        let fake = model("fake-1", Vendor::Fake);
        for (models, needed) in [
            (vec![claude.clone(), codex.clone()], vec![Vendor::Claude]),
            (vec![codex.clone(), claude.clone()], vec![Vendor::Codex]),
            (vec![fake, claude], vec![]),
            (vec![], vec![]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let e = Engine::open(
                Config::dev(dir.path(), "unused-dvb".into()),
                crate::EngineOptions {
                    pool: Some(dvb_core::ModelPool { models }),
                    ..Default::default()
                },
            )
            .unwrap();
            let logins = get_logins(State(e.clone())).await.0;
            assert_eq!(logins.needed, needed);
        }
        // An older engine's reply still reads.
        let old: Logins = serde_json::from_str(r#"{"claude":true,"codex":false}"#).unwrap();
        assert!(old.needed.is_empty());
    }

    #[tokio::test]
    async fn a_login_a_run_found_refused_is_expired_until_it_is_written_again() {
        use dvb_core::event::{EndReason, PreflightCode};
        use dvb_core::{Actor, Clock, EventKind, Timestamp};
        let dir = tempfile::tempdir().unwrap();
        let clock = std::sync::Arc::new(dvb_core::FakeClock::at(Timestamp(2_000_000_000_000)));
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            crate::EngineOptions {
                clock: Some(clock.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let logins = e.cfg.paths.work.parent().unwrap().join("logins");
        let file = logins.join("claude/.credentials.json");
        std::fs::create_dir_all(logins.join("claude")).unwrap();
        std::fs::write(&file, "{}").unwrap();
        // Written well before the runs below.
        let written = |at: i64| {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at.unsigned_abs()))
                .unwrap();
        };
        written(1_000_000_000_000);
        let ends = |run: &str, reason: EndReason| {
            let a = dvb_core::RunAssignment {
                review_stage: None,
                goal_version: None,
                run: RunId::new(run),
                task: Some(dvb_core::TaskId::new("t")),
                role: dvb_core::RoleId::new("backend"),
                hire: dvb_core::HireId::new("h"),
                model: "claude-sonnet-5-5".into(),
                vendor: Vendor::Claude,
                effort: dvb_core::Effort::Medium,
                reason: "build".into(),
                reviews: None,
                base: None,
                routine: false,
            };
            e.append_checked(
                Some(&dvb_core::ProjectId::new("p")),
                Actor::Engine,
                |_, _| {
                    Ok(vec![
                        EventKind::RunStarted(a),
                        EventKind::RunEnded {
                            run: RunId::new(run),
                            reason,
                            detail: None,
                            stderr: None,
                        },
                    ])
                },
            )
            .unwrap();
            clock.advance_millis(1_000);
        };
        let read = || async { get_logins(State(e.clone())).await.0 };
        ends("r1", EndReason::Crashed);
        let ok = read().await;
        assert!(ok.claude && ok.expired.is_empty(), "{ok:?}");
        for refused in [
            EndReason::Login(Vendor::Claude),
            EndReason::Preflight(PreflightCode::PfLoginMissing),
        ] {
            ends("r2", refused);
            let expired = read().await;
            assert!(!expired.claude, "{expired:?}");
            assert_eq!(expired.expired, vec![Vendor::Claude]);
            assert_eq!(logged_in(&e), [("claude", false), ("codex", false)]);
            // A new login rewrites the file.
            written(clock.now().millis());
            let again = read().await;
            assert!(again.claude && again.expired.is_empty(), "{again:?}");
            written(1_000_000_000_000);
            ends("r3", EndReason::Completed);
            assert!(read().await.claude);
        }
    }

    #[test]
    fn a_linked_login_folder_or_file_is_no_login() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            Default::default(),
        )
        .unwrap();
        let logins = e.cfg.paths.work.parent().unwrap().join("logins");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join(".credentials.json"), "{}").unwrap();
        std::fs::write(elsewhere.join("auth.json"), "{}").unwrap();
        std::fs::create_dir_all(logins.join("codex")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, logins.join("claude")).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("auth.json"), logins.join("codex/auth.json"))
            .unwrap();
        assert_eq!(logged_in(&e), [("claude", false), ("codex", false)]);
        std::fs::remove_file(logins.join("claude")).unwrap();
        std::fs::remove_file(logins.join("codex/auth.json")).unwrap();
        std::fs::create_dir(logins.join("claude")).unwrap();
        std::fs::rename(
            elsewhere.join(".credentials.json"),
            logins.join("claude/.credentials.json"),
        )
        .unwrap();
        std::fs::rename(elsewhere.join("auth.json"), logins.join("codex/auth.json")).unwrap();
        assert_eq!(logged_in(&e), [("claude", true), ("codex", true)]);
    }

    #[tokio::test(start_paused = true)]
    async fn silent_codex_login_gets_the_owner_wait_and_keeps_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            crate::EngineOptions {
                clock: Some(std::sync::Arc::new(dvb_core::FakeClock::default())),
                ..Default::default()
            },
        )
        .unwrap();
        let run = RunId::new("01M5A00000000000000000G1N0");
        let work = e.cfg.paths.work.join(run.as_str());
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("env"), "DVB_LOGIN=1\nDVB_VENDOR=codex\n").unwrap();
        std::fs::write(
            work.join("login.json"),
            r#"{"url":"https://example.invalid/auth"}"#,
        )
        .unwrap();
        let reply = finish(
            &e,
            Vendor::Codex,
            LoginCode {
                run: run.clone(),
                code: String::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(reply.run, run);
        assert_eq!(reply.status, LoginStatus::Pending);
        assert_eq!(reply.prompt, PENDING);
        assert_eq!(serde_json::to_value(reply).unwrap()["status"], "pending");
        let deadline: i64 = std::fs::read_to_string(work.join("login-deadline"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(deadline, 15 * 60 * 1000);
    }

    #[tokio::test]
    async fn a_login_run_id_names_no_path_beyond_work() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            Default::default(),
        )
        .unwrap();
        // A directory that looks like a login run, beside `work/`.
        let beside = e.cfg.paths.work.parent().unwrap().join("beside");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(beside.join("env"), "DVB_LOGIN=1\nDVB_VENDOR=codex\n").unwrap();
        std::fs::write(beside.join("login.json"), r#"{"url":"u"}"#).unwrap();
        std::fs::write(beside.join("login-result"), "ok").unwrap();
        let reply = finish(
            &e,
            Vendor::Codex,
            LoginCode {
                run: RunId::new("../beside"),
                code: "pasted".into(),
            },
        )
        .await;
        assert!(matches!(reply, Err(Fail::NotFound(_))), "{reply:?}");
        assert!(!beside.join("code").exists());
    }

    /// A run that started on the old login and ends refused after
    /// `dvb login` rewrote the file does not mark the new login expired.
    #[tokio::test]
    async fn a_run_started_before_a_new_login_does_not_mark_it_expired() {
        use dvb_core::event::EndReason;
        use dvb_core::{Actor, Clock, EventKind, Timestamp};
        let dir = tempfile::tempdir().unwrap();
        let clock = std::sync::Arc::new(dvb_core::FakeClock::at(Timestamp(2_000_000_000_000)));
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            crate::EngineOptions {
                clock: Some(clock.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let logins = e.cfg.paths.work.parent().unwrap().join("logins");
        let file = logins.join("claude/.credentials.json");
        std::fs::create_dir_all(logins.join("claude")).unwrap();
        std::fs::write(&file, "{}").unwrap();
        let written = |at: i64| {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at.unsigned_abs()))
                .unwrap();
        };
        written(1_000_000_000_000);
        let project = dvb_core::ProjectId::new("p");
        let append = |kind: EventKind| {
            e.append_checked(Some(&project), Actor::Engine, |_, _| Ok(vec![kind.clone()]))
                .unwrap();
        };
        // r1 starts on the old (soon refused) login.
        append(EventKind::RunStarted(dvb_core::RunAssignment {
            review_stage: None,
            goal_version: None,
            run: RunId::new("r1"),
            task: Some(dvb_core::TaskId::new("t")),
            role: dvb_core::RoleId::new("backend"),
            hire: dvb_core::HireId::new("h"),
            model: "claude-sonnet-5-5".into(),
            vendor: Vendor::Claude,
            effort: dvb_core::Effort::Medium,
            reason: "build".into(),
            reviews: None,
            base: None,
            routine: false,
        }));
        // The owner signs in again while r1 is still running.
        clock.advance_millis(500);
        written(clock.now().millis());
        assert!(get_logins(State(e.clone())).await.0.claude);
        // r1, on the old token, ends refused after the new login was written.
        clock.advance_millis(500);
        append(EventKind::RunEnded {
            run: RunId::new("r1"),
            reason: EndReason::Login(Vendor::Claude),
            detail: None,
            stderr: None,
        });
        let after = get_logins(State(e.clone())).await.0;
        // The fresh login stays signed in.
        assert!(
            after.claude && after.expired.is_empty(),
            "fresh login reported as {after:?}"
        );
    }

    /// After a re-login, a run on the new login ends refused, then a run that
    /// started on the old one ends refused later: the newer refusal still counts.
    #[tokio::test]
    async fn an_older_run_ending_later_does_not_hide_a_new_logins_refusal() {
        use dvb_core::event::EndReason;
        use dvb_core::{Actor, Clock, EventKind, Timestamp};
        let dir = tempfile::tempdir().unwrap();
        let clock = std::sync::Arc::new(dvb_core::FakeClock::at(Timestamp(2_000_000_000_000)));
        let e = Engine::open(
            Config::dev(dir.path(), "unused-dvb".into()),
            crate::EngineOptions {
                clock: Some(clock.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let logins = e.cfg.paths.work.parent().unwrap().join("logins");
        let file = logins.join("claude/.credentials.json");
        std::fs::create_dir_all(logins.join("claude")).unwrap();
        std::fs::write(&file, "{}").unwrap();
        let written = |at: i64| {
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_millis(at.unsigned_abs()))
                .unwrap();
        };
        written(1_000_000_000_000);
        let project = dvb_core::ProjectId::new("p");
        let append = |kind: EventKind| {
            e.append_checked(Some(&project), Actor::Engine, |_, _| Ok(vec![kind.clone()]))
                .unwrap();
            clock.advance_millis(500);
        };
        let starts = |run: &str| {
            append(EventKind::RunStarted(dvb_core::RunAssignment {
                review_stage: None,
                goal_version: None,
                run: RunId::new(run),
                task: Some(dvb_core::TaskId::new("t")),
                role: dvb_core::RoleId::new("backend"),
                hire: dvb_core::HireId::new("h"),
                model: "claude-sonnet-5-5".into(),
                vendor: Vendor::Claude,
                effort: dvb_core::Effort::Medium,
                reason: "build".into(),
                reviews: None,
                base: None,
                routine: false,
            }));
        };
        let refused = |run: &str| {
            append(EventKind::RunEnded {
                run: RunId::new(run),
                reason: EndReason::Login(Vendor::Claude),
                detail: None,
                stderr: None,
            });
        };
        // Run A starts on the old login; the owner signs in again.
        starts("a");
        written(clock.now().millis());
        clock.advance_millis(500);
        // Run B starts on the new login and ends refused.
        starts("b");
        refused("b");
        assert_eq!(
            get_logins(State(e.clone())).await.0.expired,
            vec![Vendor::Claude]
        );
        // Run A, on the old login, ends refused later.
        refused("a");
        let after = get_logins(State(e.clone())).await.0;
        assert!(!after.claude, "{after:?}");
        assert_eq!(after.expired, vec![Vendor::Claude]);
    }
}
