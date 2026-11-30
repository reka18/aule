//! The `aule init` wizard end to end: scripted answers, a fake host, and a
//! mock GitHub that the wizard's own `aule doctor` run also talks to.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use aule::config::{Config, JobUser, UserDb};
use aule::doctor;
use aule::init::{self, Error, Host, Prompt, Service};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// Answers given in order; every prompt and message is kept in `log`.
struct Script {
    answers: VecDeque<String>,
    log: Vec<String>,
    /// Someone is at the keyboard.
    interactive: bool,
}

impl Script {
    fn new(answers: &[&str]) -> Self {
        Script {
            answers: answers.iter().map(|s| (*s).to_owned()).collect(),
            log: vec![],
            interactive: false,
        }
    }
    fn next(&mut self, prompt: &str) -> String {
        self.log.push(format!("? {prompt}"));
        self.answers
            .pop_front()
            .unwrap_or_else(|| panic!("ran out of answers at {prompt:?}\n{}", self.log.join("\n")))
    }
    fn text(&self) -> String {
        self.log.join("\n")
    }
}

impl Prompt for Script {
    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> std::io::Result<usize> {
        let a = self.next(prompt);
        Ok(if a.is_empty() {
            default
        } else {
            a.parse().expect("select index")
        }
        .min(items.len() - 1))
    }
    fn input(&mut self, prompt: &str, default: &str) -> std::io::Result<String> {
        let a = self.next(prompt);
        Ok(if a == "<default>" {
            default.to_owned()
        } else {
            a
        })
    }
    fn secret(&mut self, prompt: &str) -> std::io::Result<String> {
        Ok(self.next(prompt))
    }
    fn confirm(&mut self, prompt: &str, default: bool) -> std::io::Result<bool> {
        Ok(match self.next(prompt).as_str() {
            "y" => true,
            "n" => false,
            _ => default,
        })
    }
    fn say(&mut self, line: &str) {
        self.log.push(line.to_owned());
    }
    fn interactive(&self) -> bool {
        self.interactive
    }
}

// A fake machine: each yes/no is its own setting.
#[allow(clippy::struct_excessive_bools)]
struct FakeHost {
    root: bool,
    docker: bool,
    service: Service,
    created: RefCell<Vec<String>>,
    started: RefCell<Vec<bool>>,
    /// The binary running init.
    exe: PathBuf,
    /// Why the binary isn't root-only, if it isn't.
    binary_warning: Option<String>,
    installed: RefCell<Vec<PathBuf>>,
    /// The root-owned copy is already this binary.
    copy_is_current: bool,
    /// Installing the copy fails with this.
    copy_fails: Option<String>,
    /// Why a copy would be no safer, if it wouldn't be.
    copy_blocked: Option<String>,
    copies: RefCell<u32>,
    /// Each re-pointing of the service: from, to.
    repointed: RefCell<Vec<(PathBuf, PathBuf)>>,
    /// Each start through a reload: whether the service was running.
    reloaded: RefCell<Vec<bool>>,
    /// The Git LFS filter's state on this fake machine.
    lfs: aule::lfs::State,
    /// Setting the filter fails with this.
    lfs_fails: Option<String>,
    /// Each time the filter was set.
    lfs_set: RefCell<Vec<aule::lfs::Fix>>,
    /// The service manager still holds the definition from before a change.
    definition_not_loaded: bool,
    /// The running service was started before its binary was replaced.
    runs_old_binary: bool,
    /// Where the root-owned copy goes on this fake machine.
    copy_path: PathBuf,
    env: FakeEnv,
}

impl FakeHost {
    fn new() -> Self {
        FakeHost {
            root: true,
            docker: true,
            service: Service::Inactive,
            created: RefCell::default(),
            started: RefCell::default(),
            exe: PathBuf::from("/opt/homebrew/opt/aule/bin/aule"),
            binary_warning: None,
            installed: RefCell::default(),
            copy_is_current: false,
            copy_fails: None,
            copy_blocked: None,
            copies: RefCell::default(),
            repointed: RefCell::default(),
            reloaded: RefCell::default(),
            lfs: aule::lfs::State::Set,
            lfs_fails: None,
            lfs_set: RefCell::default(),
            definition_not_loaded: false,
            runs_old_binary: false,
            copy_path: PathBuf::from("/usr/local/bin/aule"),
            env: FakeEnv::default(),
        }
    }
}

/// The accounts the tests know, so they don't depend on the machine's own
/// users and groups (macOS has no `docker` group, for one).
struct FakeUsers;

impl UserDb for FakeUsers {
    fn lookup(&self, name: &str) -> Option<JobUser> {
        match name {
            "nobody" => Some(JobUser {
                name: "nobody".into(),
                uid: 65534,
                gid: 65534,
                home: "/nonexistent".into(),
            }),
            "admin-person" => Some(JobUser {
                name: name.into(),
                uid: 1000,
                gid: 1000,
                home: "/home/a".into(),
            }),
            _ => None,
        }
    }
    fn current(&self) -> Option<JobUser> {
        Some(JobUser {
            name: "aule".into(),
            uid: 990,
            gid: 990,
            home: "/var/lib/aule".into(),
        })
    }
    fn group(&self, name: &str) -> Option<(u32, Vec<String>)> {
        (name == "docker").then(|| (984, Vec::new()))
    }
}

/// A machine with the fake accounts where every tool is installed.
#[derive(Default)]
struct FakeEnv {
    /// The binary the fake service runs, and why it isn't root-only, if it isn't.
    service_binary: Option<(PathBuf, Option<String>)>,
}

impl doctor::Env for FakeEnv {
    fn users(&self) -> &dyn UserDb {
        &FakeUsers
    }
    fn find_tool(&self, tool: &str, _path: &str) -> Option<PathBuf> {
        Some(Path::new("/fake/bin").join(tool))
    }
    // Not this Mac's developer tools either.
    fn developer_dir(&self) -> Option<Result<PathBuf, String>> {
        None
    }
    // The fake machine's service, never the real one's.
    fn service_binary(&self) -> Result<Option<PathBuf>, String> {
        Ok(self.service_binary.as_ref().map(|(bin, _)| bin.clone()))
    }
    fn current_exe(&self) -> std::io::Result<PathBuf> {
        match &self.service_binary {
            Some((bin, _)) => Ok(bin.clone()),
            None => Err(std::io::Error::other("no service in this test")),
        }
    }
    fn not_root_only(&self, _exe: &Path) -> Option<String> {
        self.service_binary
            .as_ref()
            .and_then(|(_, why)| why.clone())
    }
}

impl Host for FakeHost {
    fn is_root(&self) -> bool {
        self.root
    }
    fn user(&self, name: &str) -> Option<JobUser> {
        FakeUsers.lookup(name)
    }
    fn doctor_env(&self) -> &dyn doctor::Env {
        &self.env
    }
    fn privileged(&self, u: &JobUser) -> Option<String> {
        (u.name == "admin-person").then(|| "it is in group sudo".into())
    }
    fn create_user(&self, name: &str) -> std::io::Result<()> {
        self.created.borrow_mut().push(name.into());
        Ok(())
    }
    fn docker_available(&self) -> bool {
        self.docker
    }
    fn cpus(&self) -> u32 {
        12
    }
    fn service(&self) -> Service {
        self.service
    }
    fn service_binary(&self) -> std::io::Result<(PathBuf, Option<String>)> {
        Ok((self.exe.clone(), self.binary_warning.clone()))
    }
    fn install_service(&self, exe: &Path) -> std::io::Result<()> {
        self.installed.borrow_mut().push(exe.to_path_buf());
        Ok(())
    }
    fn repoint_service(
        &self,
        from: &Path,
        to: &Path,
        backup_dir: &Path,
    ) -> std::io::Result<Option<PathBuf>> {
        self.repointed
            .borrow_mut()
            .push((from.to_path_buf(), to.to_path_buf()));
        Ok(Some(backup_dir.join("aule.service.bak-1")))
    }
    fn reload_service(&self, active: bool) -> std::io::Result<()> {
        self.reloaded.borrow_mut().push(active);
        Ok(())
    }
    fn lfs_state(&self) -> aule::lfs::State {
        self.lfs.clone()
    }
    fn set_lfs_filter(&self, fix: &aule::lfs::Fix) -> std::io::Result<()> {
        if let Some(e) = &self.lfs_fails {
            return Err(std::io::Error::other(e.clone()));
        }
        self.lfs_set.borrow_mut().push(fix.clone());
        Ok(())
    }
    fn definition_not_loaded(&self) -> bool {
        self.definition_not_loaded
    }
    fn runs_old_binary(&self) -> bool {
        self.runs_old_binary
    }
    fn copy_path(&self) -> PathBuf {
        self.copy_path.clone()
    }
    fn copy_is_current(&self) -> bool {
        self.copy_is_current
    }
    fn copy_blocked(&self) -> Option<String> {
        self.copy_blocked.clone()
    }
    fn install_copy(&self) -> std::io::Result<PathBuf> {
        if let Some(e) = &self.copy_fails {
            return Err(std::io::Error::other(e.clone()));
        }
        *self.copies.borrow_mut() += 1;
        Ok(self.copy_path.clone())
    }
    fn start_service(&self, restart: bool) -> std::io::Result<()> {
        self.started.borrow_mut().push(restart);
        Ok(())
    }
}

const GOOD: &str = "github_pat_good";
const NO_PERMISSION: &str = "github_pat_other_org";

/// GitHub for org `auditRAMP`: GOOD can manage runners, `NO_PERMISSION` can't,
/// anything else is a bad token.
async fn github() -> MockServer {
    let s = MockServer::start().await;
    for t in [GOOD, NO_PERMISSION] {
        Mock::given(method("GET"))
            .and(path("/user"))
            .and(header("authorization", format!("Bearer {t}").as_str()))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header(
                        "github-authentication-token-expiration",
                        "2027-11-29 15:16:30 UTC",
                    )
                    .set_body_json(json!({"login": "reka18"})),
            )
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"message": "Bad credentials"})),
        )
        .mount(&s)
        .await;
    for typed in ["auditRAMP", "auditramp"] {
        Mock::given(method("GET"))
            .and(path(format!("/orgs/{typed}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"login": "auditRAMP"})))
            .mount(&s)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/orgs/auditramp/actions/runners"))
        .and(header("authorization", format!("Bearer {GOOD}").as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"total_count": 0, "runners": []})),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/orgs/auditRAMP/actions/runners"))
        .and(header("authorization", format!("Bearer {GOOD}").as_str()))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"total_count": 0, "runners": []})),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/orgs/auditRAMP/actions/runners"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(
                json!({"message": "Resource not accessible by personal access token"}),
            ),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/orgs/auditRAMP/actions/runner-groups"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"runner_groups": [
                {"id": 1, "name": "Default", "visibility": "all"}
            ]})),
        )
        .mount(&s)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/actions/runner/releases/latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tag_name": "v2.338.2",
            "body": "<!-- BEGIN SHA linux-x64 -->baebf204307bac6193480852732f0aba2ae97b6c5597c244f4d5558390147c40<!-- END SHA linux-x64 -->\
                     <!-- BEGIN SHA linux-arm64 -->670adb2f268fe21dcbb58b3db0e0aa9d5b3bddfe2c651481336e561ff86de945<!-- END SHA linux-arm64 -->\
                     <!-- BEGIN SHA osx-arm64 -->25a065af409ffa317ab4d5a3b614dd15fc9c40f2172bc1b35a1b1258e919a388<!-- END SHA osx-arm64 -->"
        })))
        .mount(&s)
        .await;
    s
}

/// Org auditRAMP, token GOOD, default name, default label, 4 slots, user nobody,
/// docker yes, toolcache yes, cargo no, apply yes, then `last` for the
/// start/restart question.
fn happy(last: &str) -> Vec<&str> {
    vec![
        "0",
        "auditRAMP",
        GOOD,
        "<default>",
        "<default>",
        "<default>",
        "4",
        "nobody",
        "y",
        "<default>", // Git LFS: no, unless another pool uses it
        "y",
        "n",
        "y",
        last,
    ]
}

#[tokio::test]
async fn a_fresh_setup_writes_the_config_and_token_and_starts_aule() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = FakeHost::new();
    let mut s = Script::new(&happy("y"));
    let done = init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    if std::env::var_os("AULE_SHOW_TRANSCRIPT").is_some() {
        eprintln!("{log}");
    }

    assert_eq!(done.pool, "auditramp");
    assert_eq!(done.doctor_failures, 0, "{log}");
    assert_eq!(
        *host.started.borrow(),
        [false],
        "should enable --now, not restart"
    );
    assert!(host.created.borrow().is_empty());
    assert!(
        log.contains(
            "✓ token for reka18 (fine-grained) can manage runners in organization auditRAMP"
        ),
        "{log}"
    );
    assert!(
        log.contains("Runner group: Default (all repositories)"),
        "{log}"
    );
    assert!(log.contains("12 CPU threads"), "{log}");
    assert!(log.contains("runs-on: [self-hosted, auditramp]"), "{log}");

    let token = dir.path().join("secrets/auditramp.token");
    assert_eq!(
        std::fs::read_to_string(&token).unwrap(),
        format!("{GOOD}\n")
    );
    assert_eq!(
        std::fs::metadata(&token).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir.path().join("secrets"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );

    let c = Config::load(&cfg).unwrap();
    let p = &c.pools["auditramp"];
    assert_eq!(
        (p.slots, p.user.as_deref(), p.group.as_deref()),
        (4, Some("nobody"), Some("docker"))
    );
    assert_eq!(p.scope.org.as_deref(), Some("auditRAMP"));
    assert_eq!(p.caches.len(), 1);
    assert_eq!(
        c.api_url,
        gh.uri(),
        "a non-default API must be kept in the config"
    );
}

#[tokio::test]
async fn a_bad_token_and_a_token_without_permission_are_explained_and_retried() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let mut answers = vec!["0", "auditRAMP", "ghp_wrong", "y", NO_PERMISSION, "y"];
    answers.extend(happy("n").into_iter().skip(2));
    let mut s = Script::new(&answers);
    init::run(
        &mut s,
        &FakeHost::new(),
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("GitHub rejected this token (bad credentials"),
        "{log}"
    );
    assert!(
        log.contains("can't manage runners in organization auditRAMP"),
        "{log}"
    );
    assert!(
        log.contains("\"Self-hosted runners\": Read and write"),
        "{log}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("secrets/auditramp.token"))
            .unwrap()
            .trim(),
        GOOD
    );
}

#[tokio::test]
async fn adding_to_an_existing_config_keeps_its_comments_and_pools() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let before = "# my hand-written notes\nshutdown_grace = \"30m\"\n\n[pools.skeptic]  # the first pool\nscope = { org = \"SkepticDogSoftware\" }\nauth = { token_file = \"/etc/aule/secrets/skeptic.token\" }\nslots = 5\n";
    std::fs::write(&cfg, before).unwrap();
    let host = FakeHost {
        service: Service::Active,
        ..FakeHost::new()
    };
    // "Add a pool", then the usual answers.
    let mut answers = vec!["0"];
    answers.extend(happy("y"));
    let mut s = Script::new(&answers);
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let after = std::fs::read_to_string(&cfg).unwrap();
    assert!(after.starts_with("# my hand-written notes\n"), "{after}");
    assert!(
        after.contains("[pools.skeptic]  # the first pool"),
        "{after}"
    );
    assert!(after.contains("[pools.auditramp]"), "{after}");
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools.len(), 2);
    assert!(s.text().contains("already runs 5 slots"), "{}", s.text());
    assert_eq!(
        *host.started.borrow(),
        [true],
        "a running aulë is restarted"
    );
    let backups = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("aule.toml.bak-")
        })
        .count();
    assert_eq!(backups, 1);
}

#[tokio::test]
async fn the_example_config_from_install_sh_is_replaced_not_added_to() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/aule.toml.example"),
        &cfg,
    )
    .unwrap();
    let mut s = Script::new(&happy("n"));
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools.keys().collect::<Vec<_>>(), ["auditramp"]);
}

#[tokio::test]
async fn a_missing_user_is_created_and_a_privileged_one_refused() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        docker: false,
        ..FakeHost::new()
    };
    // No docker question when Docker isn't installed.
    let answers = [
        "0",
        "auditRAMP",
        GOOD,
        "<default>",
        "<default>",
        "<default>",
        "2",
        "admin-person",
        "aule-new",
        "y",
        "n", // Git LFS
        "y",
        "n",
        "y",
    ];
    let mut s = Script::new(&answers);
    let done = init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("admin-person can't run jobs: it is in group sudo"),
        "{log}"
    );
    assert_eq!(*host.created.borrow(), ["aule-new"]);
    // aule-new doesn't really exist here, so the doctor run reports it,
    // and the wizard doesn't start a service that would fail.
    assert!(done.doctor_failures > 0);
    assert!(host.started.borrow().is_empty());
    assert!(log.contains("Fix the failed checks"), "{log}");
}

#[tokio::test]
async fn the_org_is_saved_as_github_spells_it() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let mut answers = happy("n");
    answers[1] = "auditramp";
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    assert!(
        s.text().contains("(GitHub spells it auditRAMP)"),
        "{}",
        s.text()
    );
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools["auditramp"].scope.org.as_deref(), Some("auditRAMP"));
}

#[tokio::test]
async fn declining_the_summary_changes_nothing() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let mut answers = happy("y");
    answers[12] = "n"; // "Apply these changes?"
    answers.truncate(13);
    let mut s = Script::new(&answers);
    let err = init::run(
        &mut s,
        &FakeHost::new(),
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Cancelled));
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "something was written"
    );
}

#[tokio::test]
async fn it_refuses_to_run_without_root() {
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        root: false,
        ..FakeHost::new()
    };
    let err = init::run(
        &mut Script::new(&[]),
        &host,
        &dir.path().join("aule.toml"),
        None,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("sudo aule init"));
}

#[tokio::test]
async fn a_token_from_a_file_is_used_without_asking_for_one() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = FakeHost::new();
    // The happy path minus the token answer.
    let answers: Vec<&str> = happy("y").into_iter().filter(|a| *a != GOOD).collect();
    let mut s = Script::new(&answers);
    let done = init::run_with_token(&mut s, &host, &cfg, Some(&gh.uri()), Some(GOOD.into()))
        .await
        .unwrap();
    let log = s.text();
    assert_eq!(done.doctor_failures, 0, "{log}");
    assert!(!log.contains("Token (input is hidden)"), "{log}");
    assert!(log.contains("✓ token for"), "{log}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("secrets/auditramp.token"))
            .unwrap()
            .trim(),
        GOOD
    );
}

#[tokio::test]
async fn a_token_from_a_file_that_github_rejects_stops_the_wizard() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let err = init::run_with_token(
        &mut Script::new(&["0", "auditRAMP"]),
        &FakeHost::new(),
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
        Some(NO_PERMISSION.into()),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::BadToken(_)), "{err}");
    assert!(err.to_string().contains("can't manage runners"), "{err}");
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "something was written"
    );
}

#[tokio::test]
async fn a_pool_without_a_label_of_its_own_needs_a_yes() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let mut answers = happy("y");
    // No label, refuse the warning, no label again, accept. With no
    // label, the generic-labels question isn't asked.
    answers.splice(4..6, ["", "n", "", "y"]);
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert_eq!(
        log.matches("including jobs meant for other runners")
            .count(),
        2,
        "{log}"
    );
    assert!(log.contains("runs-on: [self-hosted]"), "{log}");
    assert_eq!(
        Config::load(&cfg).unwrap().pools["auditramp"].labels,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn without_a_service_it_installs_one_for_this_binary_then_starts_it() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = FakeHost {
        service: Service::NotInstalled,
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert_eq!(
        *host.installed.borrow(),
        [PathBuf::from("/opt/homebrew/opt/aule/bin/aule")],
        "{log}"
    );
    assert_eq!(*host.started.borrow(), [false], "{log}");
    assert!(log.contains("✓ installed the service"), "{log}");
    // Not "the service isn't installed" just before the offer to install it.
    assert!(!log.contains(doctor::SERVICE_BINARY), "{log}");
}

/// A running service whose binary is the file at the returned path.
fn host_with_service(dir: &Path, service: Service, why: Option<&str>) -> FakeHost {
    let bin = dir.join("aule");
    std::fs::write(&bin, "aule").unwrap();
    // init runs from the binary the service runs.
    FakeHost {
        service,
        exe: bin.clone(),
        env: FakeEnv {
            service_binary: Some((bin, why.map(str::to_owned))),
        },
        ..FakeHost::new()
    }
}

#[tokio::test]
async fn a_service_binary_others_can_change_fails_the_check_and_isn_t_restarted() {
    let gh = github().await;
    // Restarting a running service, and starting an installed one.
    for (active, why, answer, restarted) in [
        (true, None, "<default>", true),
        // A failed check: not even on a yes.
        (true, Some("/x belongs to ray"), "<default>", false),
        (true, Some("/x belongs to ray"), "y", false),
        (false, None, "<default>", true),
        (false, Some("/x belongs to ray"), "<default>", false),
        (false, Some("/x belongs to ray"), "y", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let service = if active {
            Service::Active
        } else {
            Service::Inactive
        };
        let host = host_with_service(dir.path(), service, why);
        let mut s = Script::new(&happy(answer));
        init::run(
            &mut s,
            &host,
            &dir.path().join("aule.toml"),
            Some(&gh.uri()),
        )
        .await
        .unwrap();
        let log = s.text();
        assert_eq!(
            !host.started.borrow().is_empty(),
            restarted,
            "{active} {why:?} {answer}: {log}"
        );
        assert_eq!(*host.started.borrow(), vec![active; usize::from(restarted)]);
        assert!(log.contains(doctor::SERVICE_BINARY), "{log}");
        assert_eq!(log.contains(doctor::ROOT_RISK), why.is_some(), "{log}");
    }
}

#[tokio::test]
async fn a_service_started_through_a_wrapper_isn_t_restarted_without_a_yes() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let nice = dir.path().join("nice");
    std::fs::write(&nice, "nice").unwrap();
    let host = FakeHost {
        service: Service::Active,
        env: FakeEnv {
            service_binary: Some((nice, None)),
        },
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(log.contains(doctor::UNVERIFIED), "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
}

#[tokio::test]
async fn a_failed_service_check_is_shown_even_when_no_service_file_is_found() {
    // systemd can still have a unit loaded after its file is deleted.
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        service: Service::NotInstalled,
        env: FakeEnv {
            service_binary: Some((dir.path().join("gone/aule"), None)),
        },
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(log.contains("✗ service binary"), "{log}");
    assert!(log.contains("Fix the failed checks"), "{log}");
    assert!(host.installed.borrow().is_empty(), "{log}");
}

/// `happy`, with an answer to the offer of a root-owned copy first.
fn with_copy_answer<'a>(copy: &'a str, last: &'a str) -> Vec<&'a str> {
    let mut v = vec![copy];
    v.extend(happy(last));
    v
}

fn homebrew_host() -> FakeHost {
    FakeHost {
        service: Service::NotInstalled,
        binary_warning: Some("/opt/homebrew/bin belongs to someone".into()),
        ..FakeHost::new()
    }
}

#[tokio::test]
async fn a_binary_others_can_change_gets_a_root_owned_copy_for_the_service() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = homebrew_host();
    // Every default: yes to the copy, yes to installing the service.
    let mut s = Script::new(&with_copy_answer("<default>", "<default>"));
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(
        log.contains("/opt/homebrew/bin belongs to someone, so they could change"),
        "{log}"
    );
    assert!(
        log.contains("  • install a copy of this aulë at /usr/local/bin/aule"),
        "the summary lists it: {log}"
    );
    assert_eq!(*host.copies.borrow(), 1, "{log}");
    // The copy is asked about first and made only after the summary.
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {log}"))
    };
    assert!(at("? Install a copy") < at("Summary"), "{log}");
    assert!(
        at("? Apply these changes?") < at("✓ installed a copy"),
        "{log}"
    );
    // The service runs the copy, with no warning about the binary.
    assert_eq!(
        *host.installed.borrow(),
        [PathBuf::from("/usr/local/bin/aule")],
        "{log}"
    );
    assert_eq!(*host.started.borrow(), [false], "{log}");
    assert!(!log.contains('⚠'), "{log}");
}

#[tokio::test]
async fn a_copy_that_is_already_there_is_used_without_asking() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        copy_is_current: true,
        ..homebrew_host()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("✓ /usr/local/bin/aule is a copy of this aulë that only root can change; the service will run it."),
        "{log}"
    );
    assert!(!log.contains("Install a copy"), "{log}");
    assert!(!log.contains("• install a copy"), "{log}");
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert_eq!(
        *host.installed.borrow(),
        [PathBuf::from("/usr/local/bin/aule")],
        "{log}"
    );
}

#[tokio::test]
async fn a_binary_only_root_can_change_is_not_copied() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        service: Service::NotInstalled,
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(!log.contains("a copy"), "{log}");
    assert_eq!(*host.copies.borrow(), 0, "{log}");
}

#[tokio::test]
async fn the_copy_is_not_made_when_the_summary_is_declined_and_a_failed_one_stops_init() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = homebrew_host();
    let mut answers = with_copy_answer("y", "");
    answers.pop();
    *answers.last_mut().unwrap() = "n"; // "Apply these changes?"
    let mut s = Script::new(&answers);
    let err = init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert_eq!(*host.copies.borrow(), 0, "{}", s.text());

    // The copy fails: nothing else is written, and aulë isn't started.
    let host = FakeHost {
        copy_fails: Some("no room".into()),
        ..homebrew_host()
    };
    let mut answers = with_copy_answer("y", "");
    answers.pop();
    let mut s = Script::new(&answers);
    let err = init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("no room"), "{err}");
    assert!(!cfg.exists(), "{}", s.text());
    assert!(!dir.path().join("secrets").exists(), "{}", s.text());
    assert!(host.created.borrow().is_empty());
    assert!(host.installed.borrow().is_empty());
    assert!(host.started.borrow().is_empty());
}

#[tokio::test]
async fn without_the_copy_a_binary_others_can_change_is_not_installed_without_a_yes() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = homebrew_host();
    let mut s = Script::new(&with_copy_answer("n", "<default>"));
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(
        log.contains("⚠ /opt/homebrew/bin belongs to someone"),
        "{log}"
    );
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert!(!log.contains("• install a copy"), "{log}");
    assert!(host.installed.borrow().is_empty(), "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
    assert!(log.contains("Not installed."), "{log}");

    // The same with a yes: installed anyway, for the binary as it is.
    let dir = tempfile::tempdir().unwrap();
    let mut s = Script::new(&with_copy_answer("n", "y"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    assert_eq!(
        *host.installed.borrow(),
        [PathBuf::from("/opt/homebrew/opt/aule/bin/aule")],
        "{}",
        s.text()
    );
}

#[tokio::test]
async fn a_new_config_folder_is_not_made_root_only_like_its_secrets() {
    use std::os::unix::fs::PermissionsExt;
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let etc = dir.path().join("etc-aule");
    let host = FakeHost::new();
    let mut s = Script::new(&happy("y"));
    init::run(&mut s, &host, &etc.join("aule.toml"), Some(&gh.uri()))
        .await
        .unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&etc.join("secrets")), 0o700);
    // As the umask leaves it (755 under the usual 022), not 700.
    assert_ne!(mode(&etc), 0o700);
}

#[tokio::test]
async fn a_pool_can_take_only_jobs_that_name_its_labels() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let mut answers = happy("y");
    answers[5] = "y";
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    let c = Config::load(&cfg).unwrap();
    let p = &c.pools["auditramp"];
    assert!(!p.generic_labels, "{log}");
    assert_eq!(p.labels, ["auditramp"]);
    assert!(
        std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("generic_labels = false"),
    );
    assert!(
        log.lines()
            .any(|l| l == "In workflows, target it with: runs-on: auditramp"),
        "{log}"
    );
}

#[tokio::test]
async fn by_default_a_pool_keeps_the_generic_labels() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let mut s = Script::new(&happy("y"));
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    assert!(Config::load(&cfg).unwrap().pools["auditramp"].generic_labels);
    assert!(
        !std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("generic_labels"),
        "the default isn't written out"
    );
    assert!(
        s.text()
            .contains("Take only jobs that name this pool's labels")
    );
}

/// A Homebrew aulë run on a host whose installed service runs `bin`.
fn homebrew_host_with_service(bin: &Path) -> FakeHost {
    FakeHost {
        service: Service::Active,
        env: FakeEnv {
            service_binary: Some((bin.to_path_buf(), None)),
        },
        ..homebrew_host()
    }
}

/// A Homebrew aulë whose installed service runs `bin`, which others can
/// change too.
fn homebrew_service(bin: &Path) -> FakeHost {
    FakeHost {
        env: FakeEnv {
            service_binary: Some((
                bin.to_path_buf(),
                Some("/opt/homebrew belongs to ray".into()),
            )),
        },
        ..homebrew_host_with_service(bin)
    }
}

#[tokio::test]
async fn a_service_on_a_root_only_binary_isn_t_moved_to_a_copy_of_homebrew_s() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let bin = dir.path().join("aule");
    std::fs::write(&bin, "aule").unwrap();
    let host = homebrew_host_with_service(&bin);
    let mut s = Script::new(&[]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(!log.contains("? "), "{log}");
    assert!(host.repointed.borrow().is_empty(), "{log}");
    assert_eq!(*host.copies.borrow(), 0, "{log}");
}

#[tokio::test]
async fn a_change_that_wasn_t_reloaded_is_picked_up_by_the_next_run() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    // An earlier run pointed the service here but didn't restart it.
    let host = FakeHost {
        definition_not_loaded: true,
        ..host_with_service(dir.path(), Service::Active, None)
    };
    let mut s = Script::new(&["<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("? Restart aulë on its new definition?"),
        "{log}"
    );
    assert_eq!(*host.reloaded.borrow(), [true], "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");

    // Declined again: repair doesn't call the host healthy.
    let host = FakeHost {
        definition_not_loaded: true,
        ..host_with_service(dir.path(), Service::Active, None)
    };
    let mut s = Script::new(&["n"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(host.reloaded.borrow().is_empty(), "{log}");
    assert!(log.contains(aule::service::RELOAD_COMMAND), "{log}");
    assert!(!log.contains("Nothing needed changing"), "{log}");

    // Adding a pool: the restart goes through a reload, and declining it
    // prints the commands.
    for (answer, reloaded) in [("<default>", true), ("n", false)] {
        let host = FakeHost {
            definition_not_loaded: true,
            ..host_with_service(dir.path(), Service::Active, None)
        };
        let mut answers = vec!["0"];
        answers.extend(happy(answer));
        answers[5] = if reloaded { "second" } else { "third" };
        let mut s = Script::new(&answers);
        init::run(&mut s, &host, &cfg, Some(&gh.uri()))
            .await
            .unwrap();
        let log = s.text();
        assert!(host.started.borrow().is_empty(), "{log}");
        assert_eq!(
            *host.reloaded.borrow(),
            vec![true; usize::from(reloaded)],
            "{log}"
        );
        assert_eq!(
            log.contains(aule::service::RELOAD_COMMAND),
            !reloaded,
            "{log}"
        );
    }
}

#[tokio::test]
async fn a_service_that_runs_homebrew_s_binary_is_pointed_at_the_copy() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let brew = PathBuf::from("/opt/homebrew/opt/aule/bin/aule");
    let copy = PathBuf::from("/usr/local/bin/aule");

    // Repair: one question for the copy and the move, then the summary.
    let host = homebrew_service(&brew);
    let mut s = Script::new(&["<default>", "<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("at /usr/local/bin/aule, and point the service at it?"),
        "{log}"
    );
    assert!(
        log.contains(&format!(
            "  • point the service at /usr/local/bin/aule (it runs {} now; the old definition is kept in {})",
            brew.display(),
            dir.path().display()
        )),
        "{log}"
    );
    assert_eq!(*host.copies.borrow(), 1, "{log}");
    assert_eq!(
        *host.repointed.borrow(),
        [(brew.clone(), copy.clone())],
        "{log}"
    );
    assert!(
        log.contains("✓ the service's definition now runs /usr/local/bin/aule"),
        "{log}"
    );
    assert!(
        log.contains("aule.service.bak-1"),
        "the backup is named: {log}"
    );

    // The copy is already there: only the move is asked about.
    let host = FakeHost {
        copy_is_current: true,
        ..homebrew_service(&brew)
    };
    let mut s = Script::new(&["<default>", "<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("? Point the service at /usr/local/bin/aule?"),
        "{log}"
    );
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert_eq!(
        *host.repointed.borrow(),
        [(brew.clone(), copy.clone())],
        "{log}"
    );

    // Declined, or the summary declined: nothing is moved.
    for answers in [&["n"][..], &["y", "n"][..]] {
        let host = homebrew_service(&brew);
        let mut s = Script::new(answers);
        let _ = init::repair(&mut s, &host, &cfg).await;
        assert!(host.repointed.borrow().is_empty(), "{}", s.text());
        assert_eq!(*host.copies.borrow(), 0, "{}", s.text());
    }

    // Adding a pool moves it too, in the same summary.
    let host = homebrew_service(&brew);
    let mut answers = vec!["0", "<default>"];
    answers.extend(happy("<default>"));
    answers[6] = "<default>"; // a pool name that isn't taken
    let mut s = Script::new(&answers);
    let _ = init::run(&mut s, &host, &cfg, Some(&gh.uri())).await;
    let log = s.text();
    assert!(
        log.contains("  • point the service at /usr/local/bin/aule"),
        "{log}"
    );
    assert_eq!(*host.repointed.borrow(), [(brew, copy)], "{log}");
}

#[tokio::test]
async fn a_moved_service_is_started_through_a_reload() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    // Only root can change either binary; the service runs the other one.
    let (old, new) = (dir.path().join("old/aule"), dir.path().join("new/aule"));
    for f in [&old, &new] {
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "aule").unwrap();
    }
    for (service, declined) in [
        (Service::Active, false),
        (Service::Inactive, false),
        (Service::Active, true),
    ] {
        let host = FakeHost {
            service,
            exe: new.clone(),
            env: FakeEnv {
                service_binary: Some((old.clone(), None)),
            },
            ..FakeHost::new()
        };
        // Point it here, the summary, the restart.
        let last = if declined { "n" } else { "<default>" };
        let mut s = Script::new(&["<default>", "<default>", last]);
        init::repair(&mut s, &host, &cfg).await.unwrap();
        let log = s.text();
        assert!(log.contains("? Point the service at this aulë?"), "{log}");
        assert_eq!(
            *host.repointed.borrow(),
            [(old.clone(), new.clone())],
            "{log}"
        );
        assert_eq!(*host.copies.borrow(), 0, "{log}");
        assert!(
            host.started.borrow().is_empty(),
            "never a plain restart: {log}"
        );
        if declined {
            assert!(host.reloaded.borrow().is_empty(), "{log}");
            assert!(
                log.contains(&format!(
                    "aulë keeps running the old binary until it restarts: {}",
                    aule::service::RELOAD_COMMAND
                )),
                "{log}"
            );
        } else {
            assert_eq!(
                *host.reloaded.borrow(),
                [service == Service::Active],
                "{log}"
            );
        }
    }

    // Declining the move leaves it, and repair says so.
    let host = FakeHost {
        service: Service::Active,
        exe: new.clone(),
        env: FakeEnv {
            service_binary: Some((old.clone(), None)),
        },
        ..FakeHost::new()
    };
    let mut s = Script::new(&["n"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    assert!(host.repointed.borrow().is_empty(), "{}", s.text());
    assert!(
        !s.text().contains("Nothing needed changing"),
        "{}",
        s.text()
    );
}

#[tokio::test]
async fn a_service_started_through_a_wrapper_is_not_moved() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let nice = dir.path().join("nice");
    std::fs::write(&nice, "nice").unwrap();
    // From a root-only aule and from Homebrew's: no offer either way.
    for host in [
        FakeHost {
            service: Service::Active,
            env: FakeEnv {
                service_binary: Some((nice.clone(), None)),
            },
            ..FakeHost::new()
        },
        homebrew_host_with_service(&nice),
    ] {
        let mut s = Script::new(&[]);
        init::repair(&mut s, &host, &cfg).await.unwrap();
        let log = s.text();
        assert!(!log.contains("? "), "{log}");
        assert!(host.repointed.borrow().is_empty(), "{log}");
        assert_eq!(*host.copies.borrow(), 0, "{log}");
        assert!(log.contains(doctor::UNVERIFIED), "{log}");
    }
}

#[tokio::test]
async fn a_service_that_runs_the_copy_has_it_brought_up_to_date() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = homebrew_host_with_service(Path::new("/usr/local/bin/aule"));
    let mut s = Script::new(&with_copy_answer("<default>", "<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("at /usr/local/bin/aule, which the service runs?"),
        "{log}"
    );
    assert_eq!(*host.copies.borrow(), 1, "{log}");
    assert!(host.installed.borrow().is_empty(), "{log}");

    // Already up to date: said, not asked.
    let host = FakeHost {
        copy_is_current: true,
        ..homebrew_host_with_service(Path::new("/usr/local/bin/aule"))
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(&mut s, &host, &dir.path().join("b.toml"), Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(
        log.contains("only root can change; the service runs it."),
        "{log}"
    );
    assert_eq!(*host.copies.borrow(), 0, "{log}");
}

#[tokio::test]
async fn no_copy_is_offered_where_it_would_be_no_safer() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let host = FakeHost {
        copy_blocked: Some("/usr/local/bin belongs to ray".into()),
        ..homebrew_host()
    };
    // No answer for a copy question: there is none. The service isn't
    // installed for the binary as it is without a yes.
    let mut s = Script::new(&happy("<default>"));
    init::run(
        &mut s,
        &host,
        &dir.path().join("aule.toml"),
        Some(&gh.uri()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("would be no safer (/usr/local/bin belongs to ray), so none is offered"),
        "{log}"
    );
    assert!(!log.contains("? Install a copy"), "{log}");
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert!(host.installed.borrow().is_empty(), "{log}");
}

/// A config with one pool, made by a first run of init on a plain host.
async fn config_with_a_pool(dir: &Path, gh: &MockServer) -> PathBuf {
    let cfg = dir.join("aule.toml");
    let mut s = Script::new(&happy("<default>"));
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    cfg
}

/// A Homebrew aulë on a host whose running service runs the root-owned
/// copy, which is a real file in `dir` so doctor can check it.
fn host_running_the_copy(dir: &Path) -> FakeHost {
    let copy = dir.join("copy/aule");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, "aule").unwrap();
    FakeHost {
        copy_path: copy.clone(),
        ..homebrew_host_with_service(&copy)
    }
}

#[tokio::test]
async fn repair_on_a_healthy_host_asks_nothing_and_changes_nothing() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let before = std::fs::read_to_string(&cfg).unwrap();
    let host = host_with_service(dir.path(), Service::Active, None);
    let mut s = Script::new(&[]);
    let done = init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert_eq!(done.doctor_failures, 0, "{log}");
    assert!(!log.contains("? "), "no question: {log}");
    assert!(log.contains("Existing pools in"), "{log}");
    assert!(log.contains("✓ only root can change this aulë"), "{log}");
    assert!(log.contains("Checking this host (aule doctor):"), "{log}");
    assert!(log.contains("auditramp: "), "doctor checks the pool: {log}");
    assert!(log.contains("nothing changed, so no restart"), "{log}");
    assert!(log.contains("Nothing needed changing."), "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
}

#[tokio::test]
async fn repair_brings_the_copy_up_to_date_and_then_offers_a_restart() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let before = std::fs::read_to_string(&cfg).unwrap();
    let host = host_running_the_copy(dir.path());
    // The copy, the summary, the restart: every default.
    let mut s = Script::new(&["<default>", "<default>", "<default>"]);
    let done = init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert_eq!(done.doctor_failures, 0, "{log}");
    assert!(log.contains("which the service runs?"), "{log}");
    assert!(log.contains("  • install a copy of this aulë at"), "{log}");
    assert_eq!(*host.copies.borrow(), 1, "{log}");
    assert!(log.contains("? Restart aulë to run the new copy?"), "{log}");
    assert_eq!(*host.started.borrow(), [true], "{log}");
    assert!(!log.contains("GitHub"), "no pool questions: {log}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

    // Declining the summary: nothing is copied or restarted.
    let host = host_running_the_copy(dir.path());
    let mut s = Script::new(&["y", "n"]);
    let err = init::repair(&mut s, &host, &cfg).await.unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    assert_eq!(*host.copies.borrow(), 0);
    assert!(host.started.borrow().is_empty());

    // Declining the copy: nothing changed, so no restart either.
    let host = host_running_the_copy(dir.path());
    let mut s = Script::new(&["n"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert_eq!(*host.copies.borrow(), 0, "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
    assert!(log.contains("nothing changed, so no restart"), "{log}");
    assert!(
        log.ends_with("Done. Nothing was changed; see the warnings above."),
        "the stale copy was left alone: {log}"
    );
}

#[tokio::test]
async fn repair_says_what_it_did_and_what_is_still_old() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;

    // The copy is installed but the restart declined.
    let host = host_running_the_copy(dir.path());
    let mut s = Script::new(&["y", "y", "n"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(host.started.borrow().is_empty(), "{log}");
    assert!(
        log.contains("aulë keeps running the old binary until it restarts:"),
        "{log}"
    );

    // The next run: the copy is current, but aulë still runs the old one.
    let host = FakeHost {
        copy_is_current: true,
        runs_old_binary: true,
        ..host_running_the_copy(dir.path())
    };
    let mut s = Script::new(&["<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("? aulë was started before its binary"),
        "{log}"
    );
    assert_eq!(*host.started.borrow(), [true], "{log}");
    assert!(
        log.ends_with("Done. Check on it with: aule status"),
        "{log}"
    );

    // A stopped service is started: that is a change too.
    let host = host_with_service(dir.path(), Service::Inactive, None);
    let mut s = Script::new(&["<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert_eq!(*host.started.borrow(), [false], "{log}");
    assert!(
        log.ends_with("Done. Check on it with: aule status"),
        "{log}"
    );
    assert!(!log.contains("Nothing needed changing"), "{log}");
}

#[tokio::test]
async fn repair_doesn_t_restart_after_a_failed_check() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    // The service's binary is gone: doctor fails on it.
    let host = host_running_the_copy(dir.path());
    std::fs::remove_file(&host.copy_path).unwrap();
    let mut s = Script::new(&["<default>", "<default>"]);
    let done = init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(done.doctor_failures > 0, "{log}");
    assert_eq!(*host.copies.borrow(), 1, "{log}");
    assert!(log.contains("Fix the failed checks"), "{log}");
    assert!(
        log.ends_with("Not done: see the failed checks above."),
        "{log}"
    );
    assert!(!log.contains("? Restart"), "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
}

#[tokio::test]
async fn repair_needs_root_and_a_pool() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let mut s = Script::new(&[]);
    let err = init::repair(&mut s, &FakeHost::new(), &dir.path().join("aule.toml"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NoPools(..)), "{err}");
    // This binary by its full path: plain `aule` under sudo may be another.
    assert!(
        err.to_string()
            .ends_with("add one with: sudo /opt/homebrew/opt/aule/bin/aule init"),
        "{err}"
    );

    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let host = FakeHost {
        root: false,
        ..FakeHost::new()
    };
    let err = init::repair(&mut s, &host, &cfg).await.unwrap_err();
    assert!(
        err.to_string()
            .ends_with("sudo /opt/homebrew/opt/aule/bin/aule init --repair"),
        "{err}"
    );
}

#[tokio::test]
async fn a_host_with_pools_is_asked_whether_to_add_one_or_repair() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let before = std::fs::read_to_string(&cfg).unwrap();
    let host = host_with_service(dir.path(), Service::Active, None);
    // "Check and repair this host": no pool questions follow.
    let mut s = Script::new(&["1"]);
    let done = init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(log.contains("? What would you like to do?"), "{log}");
    assert!(log.contains("aulë repair:"), "{log}");
    assert_eq!(done.pool, "", "{log}");
    assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);

    // A host without pools isn't asked.
    let fresh = dir.path().join("fresh.toml");
    let mut s = Script::new(&happy("<default>"));
    init::run(&mut s, &FakeHost::new(), &fresh, Some(&gh.uri()))
        .await
        .unwrap();
    assert!(!s.text().contains("What would you like to do?"));
}

fn brew_git() -> aule::lfs::Fix {
    aule::lfs::Fix {
        git: PathBuf::from("/opt/homebrew/Cellar/git/2.50.0/bin/git"),
        as_user: Some("ray".into()),
    }
}

/// `happy`, saying yes to Git LFS.
fn happy_with_lfs(last: &str) -> Vec<&str> {
    let mut v = happy(last);
    v[9] = "y";
    v
}

#[tokio::test]
async fn a_pool_whose_jobs_use_git_lfs_requires_it_and_gets_the_filter_set() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = FakeHost {
        lfs: aule::lfs::State::Missing(brew_git()),
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy_with_lfs("<default>"));
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    let c = Config::load(&cfg).unwrap();
    assert!(
        c.pools["auditramp"]
            .require_tools
            .contains(&"git-lfs".to_owned()),
        "{log}"
    );
    assert!(
        log.contains(
            "  • set the Git LFS filter in the system config of \
             /opt/homebrew/Cellar/git/2.50.0/bin/git (git config --system, run as ray)"
        ),
        "{log}"
    );
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {log}"))
    };
    assert!(
        at("? Apply these changes?") < at("✓ set the Git LFS filter"),
        "{log}"
    );
    assert_eq!(*host.lfs_set.borrow(), [brew_git()], "{log}");

    // A second pool: the question now defaults to yes, and a filter that
    // is there is left alone.
    let host = FakeHost::new();
    let mut answers = vec!["0"];
    answers.extend(happy("<default>"));
    answers[5] = "second";
    let mut s = Script::new(&answers);
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools.len(), 2, "{}", s.text());
    assert!(
        c.pools
            .values()
            .all(|p| p.require_tools.contains(&"git-lfs".to_owned())),
        "{}",
        s.text()
    );
    assert!(host.lfs_set.borrow().is_empty(), "{}", s.text());
    assert!(
        !s.text().contains("• set the Git LFS filter"),
        "{}",
        s.text()
    );
}

#[tokio::test]
async fn a_pool_without_git_lfs_doesn_t_touch_git_s_config() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let host = FakeHost {
        lfs: aule::lfs::State::Missing(brew_git()),
        ..FakeHost::new()
    };
    let mut s = Script::new(&happy("<default>"));
    init::run(&mut s, &host, &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let c = Config::load(&cfg).unwrap();
    assert!(
        !c.pools["auditramp"]
            .require_tools
            .contains(&"git-lfs".to_owned())
    );
    assert!(host.lfs_set.borrow().is_empty(), "{}", s.text());
    assert!(!s.text().contains("LFS filter"), "{}", s.text());

    // Nor does repair, when no pool requires git-lfs.
    let host = FakeHost {
        lfs: aule::lfs::State::Missing(brew_git()),
        ..host_with_service(dir.path(), Service::Active, None)
    };
    let mut s = Script::new(&[]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    assert!(host.lfs_set.borrow().is_empty(), "{}", s.text());
    assert!(!s.text().contains("LFS filter"), "{}", s.text());
}

#[tokio::test]
async fn repair_sets_a_missing_git_lfs_filter_and_says_when_it_can_t() {
    use aule::lfs::State;
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    let mut s = Script::new(&happy_with_lfs("<default>"));
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let with = |lfs: State| FakeHost {
        lfs,
        ..host_with_service(dir.path(), Service::Active, None)
    };

    // Missing: listed, confirmed, set. No restart: git reads it each time.
    let host = with(State::Missing(brew_git()));
    let mut s = Script::new(&["<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(log.contains("  • set the Git LFS filter"), "{log}");
    assert_eq!(*host.lfs_set.borrow(), [brew_git()], "{log}");
    assert!(host.started.borrow().is_empty(), "{log}");
    assert!(log.contains("nothing changed, so no restart"), "{log}");

    // Setting it fails: said, and repair carries on to doctor.
    let host = FakeHost {
        lfs_fails: Some("could not lock config file".into()),
        ..with(State::Missing(brew_git()))
    };
    let mut s = Script::new(&["<default>"]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("✗ couldn't set the Git LFS filter: could not lock config file"),
        "{log}"
    );
    assert!(log.contains("Checking this host"), "{log}");
    assert!(!log.contains("Nothing needed changing"), "{log}");

    // Declined: not set.
    let host = with(State::Missing(brew_git()));
    let mut s = Script::new(&["n"]);
    assert!(init::repair(&mut s, &host, &cfg).await.is_err());
    assert!(host.lfs_set.borrow().is_empty());

    // There already: said, nothing asked.
    let host = with(State::Set);
    let mut s = Script::new(&[]);
    init::repair(&mut s, &host, &cfg).await.unwrap();
    let log = s.text();
    assert!(
        log.contains("✓ git's system config has the Git LFS filter"),
        "{log}"
    );
    assert!(log.contains("Nothing needed changing."), "{log}");

    // git-lfs isn't installed, or the filter can't be set: said, with
    // what to do, and the host isn't called healthy.
    for (state, text) in [
        (State::NoGitLfs, "git-lfs isn't on the default PATH"),
        (
            State::CantSet("/opt/homebrew belongs to ray".into()),
            "can't be checked or set from here: /opt/homebrew belongs to ray",
        ),
    ] {
        let host = with(state);
        let mut s = Script::new(&[]);
        init::repair(&mut s, &host, &cfg).await.unwrap();
        let log = s.text();
        assert!(log.contains(text), "{log}");
        assert!(host.lfs_set.borrow().is_empty(), "{log}");
        assert!(!log.contains("Nothing needed changing"), "{log}");
    }
}

#[tokio::test]
async fn a_rejected_token_file_is_explained_and_another_token_asked_for_at_a_terminal() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    // The usual answers: after the organization comes a token, typed.
    let mut s = Script::new(&happy("<default>"));
    s.interactive = true;
    init::run_with_token(
        &mut s,
        &FakeHost::new(),
        &cfg,
        Some(&gh.uri()),
        Some(NO_PERMISSION.into()),
    )
    .await
    .unwrap();
    let log = s.text();
    assert!(
        log.contains("✗ the token from --token-file can't be used:"),
        "{log}"
    );
    assert!(log.contains("can't manage runners"), "{log}");
    assert!(log.contains("? Token (input is hidden)"), "{log}");
    let saved = std::fs::read_to_string(dir.path().join("secrets/auditramp.token")).unwrap();
    assert_eq!(saved.trim(), GOOD, "the typed token is the one saved");
}

#[tokio::test]
async fn a_second_pool_for_the_same_organization_is_offered_the_first_one_s_token() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    let first = dir.path().join("secrets/auditramp.token");

    // Yes (the default): no token is asked for. GitHub's spelling of the
    // organization isn't needed to find it.
    let answers = [
        "0",
        "0",
        "auditramp",
        "<default>",
        "<default>",
        "<default>",
        "<default>",
        "2",
        "nobody",
        "y",
        "<default>",
        "y",
        "n",
        "y",
        "<default>",
    ];
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(
        log.contains(&format!(
            "Pool auditramp already has a token for auditramp ({})",
            first.display()
        )),
        "{log}"
    );
    assert!(log.contains("? Use the same token for this pool?"), "{log}");
    assert!(!log.contains("? Token (input is hidden)"), "{log}");
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools.len(), 2, "{log}");
    // The new pool has its own copy, root's alone.
    let second = dir.path().join("secrets/auditramp-2.token");
    assert_eq!(
        c.pools["auditramp-2"].auth.token_file.as_deref(),
        Some(second.as_path()),
        "{log}"
    );
    assert_eq!(std::fs::read_to_string(&second).unwrap().trim(), GOOD);
    let mode = std::fs::metadata(&second).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "{mode:o}");

    // No: the token is asked for, and the typed one saved.
    let mut answers = vec!["0", "0", "auditRAMP", "n"];
    answers.extend(&happy("<default>")[2..]);
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    let at = |needle: &str| {
        log.find(needle)
            .unwrap_or_else(|| panic!("{needle}: {log}"))
    };
    assert!(
        at("? Use the same token for this pool?") < at("? Token (input is hidden)"),
        "{log}"
    );
    let c = Config::load(&cfg).unwrap();
    assert_eq!(c.pools.len(), 3, "{log}");

    // A token GitHub no longer accepts isn't offered: it is asked for.
    for p in c.pools.values() {
        std::fs::write(p.auth.token_file.as_ref().unwrap(), "github_pat_revoked\n").unwrap();
    }
    let mut answers = vec!["0"];
    answers.extend(happy("<default>"));
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(
        log.contains(&format!(
            "Pool auditramp's token ({}) can't be used here:",
            first.display()
        )),
        "{log}"
    );
    assert!(!log.contains("? Use the same token"), "{log}");
    assert!(log.contains("? Token (input is hidden)"), "{log}");
}

#[tokio::test]
async fn a_pool_for_another_organization_isn_t_offered_a_token() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("aule.toml");
    std::fs::create_dir(dir.path().join("secrets")).unwrap();
    let other = dir.path().join("secrets/other.token");
    std::fs::write(&other, format!("{GOOD}\n")).unwrap();
    std::fs::set_permissions(&other, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        &cfg,
        format!(
            "[pools.other]\nscope = {{ org = \"SomeoneElse\" }}\nauth = {{ token_file = \"{}\" }}\nslots = 1\n",
            other.display()
        ),
    )
    .unwrap();
    let mut answers = vec!["0"];
    answers.extend(happy("<default>"));
    let mut s = Script::new(&answers);
    init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri()))
        .await
        .unwrap();
    let log = s.text();
    assert!(!log.contains("already has a token"), "{log}");
    assert!(log.contains("? Token (input is hidden)"), "{log}");
}

#[tokio::test]
async fn a_pool_whose_token_file_is_missing_or_empty_is_passed_over() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("secrets")).unwrap();
    for (n, make) in [false, true].into_iter().enumerate() {
        let cfg = dir.path().join(format!("{n}.toml"));
        let file = dir.path().join(format!("secrets/first-{n}.token"));
        if make {
            std::fs::write(&file, "\n").unwrap();
        }
        std::fs::write(
            &cfg,
            format!(
                "[pools.first]\nscope = {{ org = \"auditRAMP\" }}\nauth = {{ token_file = \"{}\" }}\nslots = 1\n",
                file.display()
            ),
        )
        .unwrap();
        let mut answers = vec!["0"];
        answers.extend(happy("<default>"));
        let mut s = Script::new(&answers);
        let _ = init::run(&mut s, &FakeHost::new(), &cfg, Some(&gh.uri())).await;
        let log = s.text();
        assert!(!log.contains("already has a token"), "{log}");
        assert!(!log.contains("can't be used here"), "{log}");
        assert!(log.contains("? Token (input is hidden)"), "{log}");
        assert!(
            log.contains("? Apply these changes?"),
            "init went on: {log}"
        );
    }
}

#[tokio::test]
async fn when_github_can_t_be_asked_no_pool_s_token_is_called_unusable() {
    let gh = github().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config_with_a_pool(dir.path(), &gh).await;
    // Nothing listens here: every check fails without an answer.
    let mut s = Script::new(&["0", "0", "auditRAMP", "", "n"]);
    let err = init::run(&mut s, &FakeHost::new(), &cfg, Some("http://127.0.0.1:9"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err}");
    let log = s.text();
    assert!(
        log.contains("The tokens other pools use weren't checked for reuse:"),
        "{log}"
    );
    assert!(!log.contains("can't be used here"), "{log}");
}
