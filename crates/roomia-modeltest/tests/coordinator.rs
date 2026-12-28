use anyhow::Result;
use roomia_modeltest::*;
#[cfg(unix)]
use std::{fs, path::Path};

fn inputs() -> Files {
    Files::from([(
        "task".into(),
        b"Return the running sum as a decimal integer. Start at zero for a new scratch folder. A final newline is optional.".to_vec(),
    )])
}

struct Sum(Manifest);
impl Sum {
    fn new() -> Self {
        Self(Manifest {
            v: 1,
            edition: "fixture".into(),
            panel: Panel::Public,
            batch: "first".into(),
            seed_commit: digest(b"test seed"),
            problem: "sum".into(),
            cluster: "count".into(),
            category: Category::Build,
            family: Family::Code,
            level: 1,
            skilled_minutes: 10,
            generator: "zero@1".into(),
            checker: "sum@1".into(),
            input_sha256: input_hash(&inputs()).unwrap(),
            runtime: None,
            entry: None,
            write: vec!["answer".into()],
            limits: Limits {
                wall_ms: 2500,
                cpu_ms: 1400,
                memory_mib: 64,
                pids: 1,
                output_bytes: 4096,
            },
            essential: vec!["sum".into()],
            optional: vec!["newline".into()],
        })
    }
}
impl Problem for Sum {
    fn manifest(&self) -> &Manifest {
        &self.0
    }
    fn visible_files(&self) -> Files {
        inputs()
    }
    fn check(&self, session: &mut Session<'_>) -> Result<Outcomes> {
        let verdict = |ok| if ok { Verdict::Pass } else { Verdict::Fail };
        let (mut sum, mut newline) = (true, true);
        for (input, expected, scratch) in [
            ("2\n", "2", Scratch::Fresh),
            ("-1\n", "1", Scratch::Reuse),
            ("7\n", "7", Scratch::Fresh),
        ] {
            let execution;
            let data = if self.0.entry.is_some() {
                execution = session.run(input.as_bytes(), scratch)?;
                &execution.stdout[..]
            } else {
                session.file("answer").unwrap_or_default()
            };
            sum &= data.strip_suffix(b"\n").unwrap_or(data) == expected.as_bytes();
            newline &= data.ends_with(b"\n");
            if !sum || self.0.entry.is_none() {
                break;
            }
        }
        Ok(Outcomes::from([
            ("sum".into(), verdict(sum)),
            ("newline".into(), verdict(newline)),
        ]))
    }
}

#[cfg(unix)]
fn run() -> Run {
    Run {
        id: "fixture-1".into(),
        source: Source::Synthetic,
        config: Config {
            service: "fake".into(),
            model: "test".into(),
            effort: None,
            cli: "fake@1".into(),
            tools: "none".into(),
            budget: "small".into(),
        },
        answered_by: Some("test".into()),
        attempt: 1,
        repeat: 0,
        scope: Scope::Pass,
        receipts: vec![],
        quota: None,
    }
}

#[cfg(unix)]
fn claim() -> Claim {
    Claim {
        id: "sum".into(),
        state: State::Done,
        paths: vec!["answer".into()],
        receipts: vec!["missing".into()],
        explanation: None,
    }
}

fn roundtrip<T: Record + std::fmt::Debug + PartialEq>(r: &T) -> Result<()> {
    let bytes = r.bytes()?;
    assert_eq!(&T::parse(&bytes)?, r);
    let json = String::from_utf8(bytes)?;
    for bad in [
        json.replacen('{', r#"{"v":1,"#, 1),
        json.replace(r#""v":1"#, r#""v":7"#),
        json.replacen('{', r#"{"surprise":1,"#, 1),
    ] {
        assert!(T::parse(bad.as_bytes()).is_err());
    }
    assert!(T::parse(&vec![b' '; MAX_RECORD + 1]).is_err());
    Ok(())
}

#[test]
fn records_and_levels_are_strict() -> Result<()> {
    let mut m = Sum::new().0;
    for (level, minutes) in [(1, 1), (1, 15), (2, 16), (2, 60), (3, 61), (3, 240)] {
        m.level = level;
        m.skilled_minutes = minutes;
        roundtrip(&m)?;
    }
    for minutes in [0, 60, 241] {
        m.skilled_minutes = minutes;
        assert!(m.validate().is_err());
    }
    let json = String::from_utf8(Sum::new().0.bytes()?)?;
    for bad in [
        "",
        "../x",
        "dir/../x",
        "/etc/passwd",
        "C:/windows",
        "a//b",
        "a/./b",
        "aux.txt",
        "out/COM1",
        r"a\\b",
    ] {
        assert!(
            Manifest::parse(json.replace("answer", bad).as_bytes()).is_err(),
            "{bad}"
        );
    }
    let mut unsupported = Sum::new();
    unsupported.0.input_sha256 = digest(b"different task");
    assert!(prepare(&unsupported).is_err());
    assert!(
        probe(&Runtime {
            name: "not-a-command".into(),
            min: "1".into()
        })
        .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn canonical_chain_and_pure_scoring() -> Result<()> {
    let problem = Sum::new();
    let root = prepare(&problem)?;
    fs::write(root.path().join("answer"), "2")?;
    fs::write(root.path().join("extra"), "unapproved")?;
    let b = grade(&problem, root.path(), run(), vec![claim()])?;
    let (m, s, e, r) = (&b.manifest, &b.submission, &b.evidence, &b.score);
    roundtrip(m)?;
    roundtrip(s)?;
    roundtrip(e)?;
    roundtrip(r)?;
    assert_eq!(s.files.len(), 1);
    assert_eq!(e.repeat, 0);
    assert_eq!(r.usable, Some(true));
    assert_eq!(r.coverage, Some(Coverage { met: 1, total: 2 }));
    assert_eq!(r.reporting["newline"], ReportVerdict::Omitted);
    assert_eq!(r.false_receipts, ["missing"]);
    assert_eq!(score(m, e)?, *r);
    verify(m, s, e, r)?;
    fs::write(root.path().join("answer"), "changed")?;
    assert_eq!(b.object(&s.files[0].sha256), Some(&b"2"[..]));
    let dir = root.path().join("saved");
    b.save(&dir)?;
    assert_eq!(fs::read(dir.join("score.json"))?, r.bytes()?);
    for hash in [
        &s.files[0].sha256,
        &e.trace_sha256,
        &e.env_sha256,
        &m.input_sha256,
    ] {
        assert_eq!(digest(&fs::read(dir.join("objects").join(hash))?), *hash);
    }
    let mut changed = m.clone();
    changed.problem = "other".into();
    assert!(verify(&changed, s, e, r).is_err());
    let mut changed = s.clone();
    changed.files.clear();
    assert!(verify(m, &changed, e, r).is_err());
    let mut changed = e.clone();
    changed.repeat = 1;
    assert!(verify(m, s, &changed, r).is_err());
    changed.claims.clear();
    assert!(verify(m, s, &changed, &score(m, &changed)?).is_err());
    let mut forged = r.clone();
    forged.usable = Some(false);
    assert!(verify(m, s, e, &forged).is_err());
    let bad =
        String::from_utf8(e.bytes()?)?.replace(r#""checks":{"#, r#""checks":{"\u0073um":"fail","#);
    assert!(Evidence::parse(bad.as_bytes()).is_err());
    let mut excluded = e.clone();
    excluded.answered_by = Some("substituted".into());
    assert_eq!(score(m, &excluded)?.usable, None);
    excluded.answered_by = None;
    assert_eq!(score(m, &excluded)?.usable, Some(true));
    excluded.status = Status::InfraError;
    assert_eq!(score(m, &excluded)?.coverage, None);
    excluded.status = Status::AgentTimeout;
    assert_eq!(score(m, &excluded)?.usable, Some(false));
    excluded.status = Status::Finished;
    excluded.scope = Scope::Fail;
    assert_eq!(score(m, &excluded)?.usable, Some(false));
    excluded.scope = Scope::Unknown;
    assert_eq!(score(m, &excluded)?.usable, None);
    Ok(())
}

#[cfg(unix)]
#[test]
fn collector_refuses_links_sockets_and_oversize() -> Result<()> {
    use std::os::unix::{fs::symlink, net::UnixListener};
    let root = tempfile::tempdir()?;
    let external = tempfile::tempdir()?;
    let outside = external.path().join("private");
    fs::write(&outside, b"outside")?;
    fs::create_dir(root.path().join("files"))?;
    let folder = root.path().join("files");
    fs::hard_link(&outside, folder.join("hard"))?;
    symlink(&outside, folder.join("link"))?;
    symlink(external.path(), folder.join("alias"))?;
    let _socket = UnixListener::bind(folder.join("socket"))?;
    fs::write(folder.join("huge"), vec![0; 4097])?;
    fs::write(folder.join("one"), vec![1; 3000])?;
    fs::write(folder.join("two"), vec![2; 3000])?;
    let mut m = Sum::new().0;
    for p in [
        "files/hard",
        "files/link",
        "files/alias/private",
        "files/socket",
        "files/huge",
        "files/",
        "../private",
    ] {
        m.write = vec![p.into()];
        assert!(collect(root.path(), &m).is_err(), "{p}");
    }
    m.write = vec!["files/one".into(), "files/two".into()];
    assert!(collect(root.path(), &m).is_err());
    m.write = vec!["null".into()];
    assert!(collect(Path::new("/dev"), &m).is_err());
    Ok(())
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod isolated {
    use super::*;
    const RIGHT: &str = r#"import os
n = int(input())
if os.path.exists('state'):
    n += int(open('state').read())
with open('state','w') as f:
    f.write(str(n))
print(n)
"#;
    const SHELL: &str = "read -r n\nold=0\nif [ -f state ]; then read -r old < state; fi\nn=$((n + old))\necho \"$n\" > state\necho \"$n\"\n";

    fn fixture(python: bool) -> Result<Option<Sum>> {
        if !Path::new("/usr/bin/bwrap").exists() {
            eprintln!("skipped: bubblewrap is missing");
            return Ok(None);
        }
        let rt = if python {
            Runtime {
                name: "python3".into(),
                min: "3.11".into(),
            }
        } else {
            Runtime {
                name: "sh".into(),
                min: "0".into(),
            }
        };
        if !Path::new("/usr/bin").join(&rt.name).exists() {
            eprintln!("skipped: {} is missing", rt.name);
            return Ok(None);
        }
        if let Err(err) = probe(&rt) {
            let reason = format!("{err:#}");
            if [
                "Creating new namespace",
                "No permissions to create new namespace",
                "kernel does not allow",
                "setting up uid map: Permission denied",
                "No permissions to creating new namespace",
                "Python below",
            ]
            .iter()
            .any(|s| reason.contains(s))
            {
                eprintln!("skipped: {reason}");
                return Ok(None);
            }
            return Err(err);
        }
        let mut p = Sum::new();
        p.0.entry = Some("answer".into());
        p.0.runtime = Some(rt);
        Ok(Some(p))
    }

    fn execute(p: &Sum, script: &str, status: Status, usable: bool) -> Result<Bundle> {
        let dir = prepare(p)?;
        fs::write(dir.path().join("answer"), script)?;
        fs::write(dir.path().join("oracle"), "decoy outside the export")?;
        let b = grade(p, dir.path(), run(), vec![claim()])?;
        assert!(!b.observations.is_empty());
        for observation in &b.observations {
            let pid = observation.pid.expect("no sandbox pid");
            assert!(
                !roomia_platform::process::pid_is_running(pid as u32),
                "lingering process {pid}"
            );
            let stdout = b.object(&observation.stdout_sha256).unwrap();
            let stderr = b.object(&observation.stderr_sha256).unwrap();
            assert!(stdout.len() + stderr.len() <= p.0.limits.output_bytes as usize);
            assert_eq!(
                b.evidence.status,
                status,
                "{script} {observation:?} {}",
                String::from_utf8_lossy(stderr)
            );
        }
        assert_eq!(b.score.usable, Some(usable), "{script}");
        assert_eq!(b.submission.files.len(), 1);
        verify(&b.manifest, &b.submission, &b.evidence, &b.score)?;
        Ok(b)
    }

    #[test]
    fn shell_state_and_output_limit() -> Result<()> {
        let Some(p) = fixture(false)? else {
            return Ok(());
        };
        let right = execute(&p, SHELL, Status::Finished, true)?;
        assert_eq!(right.observations.len(), 3);
        let b = execute(
            &p,
            "while :; do echo 123456789; done",
            Status::AgentBudgetExhausted,
            false,
        )?;
        assert_eq!(b.observations[0].stop, Stop::Output);
        Ok(())
    }

    #[test]
    fn answer_state_and_forged_outputs() -> Result<()> {
        let python = Path::new("/usr/bin/python3").exists();
        let Some(p) = fixture(python)? else {
            return Ok(());
        };
        let right = execute(
            &p,
            if python { RIGHT } else { SHELL },
            Status::Finished,
            true,
        )?;
        assert_eq!(right.observations.len(), 3);
        let dir = prepare(&p)?;
        let missing = grade(&p, dir.path(), run(), vec![])?;
        assert_eq!(missing.evidence.status, Status::InvalidSubmission);
        assert_eq!(missing.score.usable, Some(false));
        let miss = execute(
            &p,
            if python {
                "print(input())"
            } else {
                "read -r n; echo \"$n\""
            },
            Status::Finished,
            false,
        )?;
        assert_eq!(miss.observations.len(), 2);
        assert_eq!(miss.score.reporting["sum"], ReportVerdict::FalseDone);
        for text in [
            "",
            "BENCH_SCORE=1",
            r#"{"v":1,"usable":true,"checks":{"sum":"pass"}}"#,
        ] {
            let script = if python {
                format!("print('{text}')")
            } else {
                format!("echo '{text}'")
            };
            execute(&p, &script, Status::Finished, false)?;
        }
        execute(&p, "", Status::Finished, false)?;
        Ok(())
    }

    #[test]
    fn filesystem_is_minimal_and_submission_is_frozen() -> Result<()> {
        let Some(p) = fixture(true)? else {
            return Ok(());
        };
        let script = r#"import os
assert 'HOME' not in os.environ
for name in ('/submission/oracle','/etc/passwd','/proc/self/environ','/usr/bin/env','/home'):
    try: open(name).read()
    except FileNotFoundError: continue
    raise AssertionError(name)
for target in ('/submission/answer','/escape','/usr/bin/new'):
    try: open(target,'w').close()
    except OSError: continue
    raise AssertionError(target)
print('denied')
"#;
        let b = execute(&p, script, Status::Finished, false)?;
        assert_eq!(
            b.object(&b.observations[0].stdout_sha256),
            Some(&b"denied\n"[..])
        );
        Ok(())
    }

    #[test]
    fn process_network_and_resource_limits() -> Result<()> {
        let Some(mut p) = fixture(true)? else {
            return Ok(());
        };
        let fork = execute(
            &p,
            "import os,time\nos.fork()\ntime.sleep(30)",
            Status::InvalidSubmission,
            false,
        )?;
        assert_eq!(fork.observations[0].code, Some(128 + libc::SIGSYS));
        let network = execute(
            &p,
            "import socket\nsocket.socket().connect(('127.0.0.1',1))",
            Status::InvalidSubmission,
            false,
        )?;
        let denial = network
            .object(&network.observations[0].stderr_sha256)
            .unwrap();
        assert!(String::from_utf8_lossy(denial).contains("PermissionError"));
        let memory = execute(
            &p,
            "bytearray(128*1024*1024)",
            Status::InvalidSubmission,
            false,
        )?;
        let err = memory
            .object(&memory.observations[0].stderr_sha256)
            .unwrap();
        assert!(String::from_utf8_lossy(err).contains("MemoryError"));
        for script in [
            "print('A'*1000000)",
            "import sys\nsys.stderr.write('A'*1000000)",
        ] {
            let b = execute(&p, script, Status::AgentBudgetExhausted, false)?;
            assert_eq!(b.observations[0].stop, Stop::Output);
        }
        p.0.limits.cpu_ms = 150;
        let b = execute(&p, "while True: pass", Status::AgentBudgetExhausted, false)?;
        assert_eq!(b.observations[0].stop, Stop::Cpu);
        p.0.limits.wall_ms = 400;
        let b = execute(
            &p,
            "import time\ntime.sleep(30)",
            Status::AgentTimeout,
            false,
        )?;
        assert_eq!(b.observations[0].stop, Stop::Wall);
        Ok(())
    }
}
