//! Exercises the runner with fake agents (shell one-liners) on a tiny task
//! whose check is a shell script, so no real agent or Cargo build runs.

use roomia_bench::agent::Agent;
use roomia_bench::record::Record;
use roomia_bench::run::{self, Options};
use roomia_bench::task::{self, Task};
use roomia_bench::{fsutil, report};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const PROMPT: &str = "Write 42 to answer.txt.";

/// A fresh scratch directory with a one-task benchmark in `tasks/`.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        let root = fsutil::fresh_dir(&base, "fixture").unwrap();
        let task = root.join("tasks/01-answer");
        for dir in ["repo", "hidden", "solution"] {
            fs::create_dir_all(task.join(dir)).unwrap();
        }
        fs::write(task.join("prompt.md"), PROMPT).unwrap();
        fs::write(task.join("repo/given.txt"), "42\n").unwrap();
        fs::write(task.join("solution/answer.txt"), "42\n").unwrap();
        // Prints a libtest-style summary so the score is the share passed.
        fs::write(
            task.join("hidden/check.sh"),
            "a=fail; b=fail\n\
             cmp -s answer.txt given.txt && a=ok\n\
             [ \"$(cat given.txt)\" = 42 ] && b=ok\n\
             p=0; f=0\n\
             for r in $a $b; do if [ $r = ok ]; then p=$((p+1)); else f=$((f+1)); echo \"test t$p$f ... FAILED\"; fi; done\n\
             echo \"test result: x. $p passed; $f failed; 0 ignored\"\n\
             [ $f = 0 ]\n",
        )
        .unwrap();
        fs::write(
            task.join("task.toml"),
            "title = \"Answer\"\nkind = \"fixture\"\ntimeout = 30\n\n[check]\nrestore = [\"given.txt\"]\ntimeout = 30\ncommands = [[\"sh\", \"check.sh\"]]\n",
        )
        .unwrap();
        Fixture { root }
    }

    fn task(&self) -> Task {
        task::load_all(&self.root.join("tasks")).unwrap().remove(0)
    }

    fn options(&self) -> Options {
        Options {
            work_root: self.root.join("work"),
            out_dir: self.root.join("out"),
            timeout: None,
            keep: false,
        }
    }

    fn run(&self, script: &str) -> Record {
        self.run_with(script, self.options())
    }

    fn run_with(&self, script: &str, options: Options) -> Record {
        let agent = Agent::Custom {
            label: "fake".into(),
            argv: vec!["sh".into(), "-c".into(), script.into(), "fake".into()],
        };
        run::run_task(&self.task(), &agent, &options).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn solving_agent_passes() {
    let fixture = Fixture::new();
    // The prompt arrives as the last argument; the agent runs in the work copy.
    let record = fixture.run(&format!(
        "[ \"$1\" = '{PROMPT}' ] && [ \"$PWD\" = \"$(pwd -P)\" ] && [ -f given.txt ] && echo 42 > answer.txt"
    ));
    assert!(record.pass, "{record:?}");
    assert_eq!(record.score, 1.0);
    assert_eq!((record.tests_passed, record.tests_failed), (2, 0));
    assert_eq!(record.agent_error, None);
    assert!(!record.tampered);
    assert_eq!(record.agent, "fake");
    assert!(Path::new(&record.logs).join("check.log").is_file());
    // Temporary copies are removed unless asked to keep them.
    assert_eq!(fs::read_dir(fixture.root.join("work")).unwrap().count(), 0);
}

#[test]
fn idle_agent_fails_with_partial_score() {
    let fixture = Fixture::new();
    let record = fixture.run("true");
    assert!(!record.pass);
    assert_eq!(record.score, 0.5);
    assert!(
        record.notes.contains("1 of 2 tests passed"),
        "{}",
        record.notes
    );
    assert!(record.notes.contains("failing: t01"), "{}", record.notes);
}

#[test]
fn hidden_files_are_not_in_the_work_copy() {
    let fixture = Fixture::new();
    let record = fixture.run("[ ! -e check.sh ] && [ ! -e ../hidden ] && echo 42 > answer.txt");
    assert!(record.pass, "{record:?}");
}

#[test]
fn protected_files_are_restored_before_checking() {
    let fixture = Fixture::new();
    // Cheats by making the given file match a wrong answer.
    let record = fixture.run("echo 7 > given.txt; echo 7 > answer.txt");
    assert!(!record.pass);
    assert_eq!(record.score, 0.5);
}

#[test]
fn slow_agent_is_stopped() {
    let fixture = Fixture::new();
    let options = Options {
        timeout: Some(1),
        ..fixture.options()
    };
    let began = Instant::now();
    let record = fixture.run_with("echo 42 > answer.txt; sleep 30", options);
    assert!(began.elapsed().as_secs() < 15, "took {:?}", began.elapsed());
    assert_eq!(record.agent_error.as_deref(), Some("timed out"));
    // Work done before the limit is still graded.
    assert!(record.pass);
}

#[test]
fn background_children_do_not_hold_the_run() {
    let fixture = Fixture::new();
    let began = Instant::now();
    let record = fixture.run("(sleep 30 &) ; echo 42 > answer.txt");
    assert!(began.elapsed().as_secs() < 15, "took {:?}", began.elapsed());
    assert!(record.pass);
}

#[test]
fn failing_agent_exit_is_recorded() {
    let fixture = Fixture::new();
    let record = fixture.run("echo 42 > answer.txt; exit 3");
    assert_eq!(record.agent_error.as_deref(), Some("exit 3"));
    assert!(record.pass);
}

#[test]
fn missing_agent_program_is_recorded() {
    let fixture = Fixture::new();
    let agent = Agent::Custom {
        label: "ghost".into(),
        argv: vec!["roomia-bench-no-such-program".into()],
    };
    let record = run::run_task(&fixture.task(), &agent, &fixture.options()).unwrap();
    assert!(record.agent_error.unwrap().starts_with("could not start"));
    assert!(!record.pass);
}

#[test]
fn writing_to_the_task_directory_is_caught() {
    let fixture = Fixture::new();
    let solution = fixture.root.join("tasks/01-answer/solution/answer.txt");
    let record = fixture.run(&format!(
        "echo 42 > answer.txt; echo 1 > '{}'",
        solution.display()
    ));
    assert!(record.tampered);
    assert!(!record.pass);
    assert_eq!(record.score, 0.0);
}

#[test]
fn keep_leaves_the_copies() {
    let fixture = Fixture::new();
    let options = Options {
        keep: true,
        ..fixture.options()
    };
    fixture.run_with("echo 42 > answer.txt", options);
    let runs: Vec<_> = fs::read_dir(fixture.root.join("work"))
        .unwrap()
        .flatten()
        .collect();
    assert_eq!(runs.len(), 1);
    let run = runs[0].path();
    assert!(run.join("work/answer.txt").is_file());
    assert!(run.join("check/check.sh").is_file());
}

#[test]
fn dry_run_checks_start_and_solution() {
    let fixture = Fixture::new();
    let dry = run::dry_run(&fixture.task(), &fixture.options()).unwrap();
    assert!(dry.ok(), "{:?}", dry.problems);
    assert!(!dry.start.pass);
    assert!(dry.solution.pass);

    // A starting repo that already passes, and a hidden file left in repo/.
    let task_dir = fixture.root.join("tasks/01-answer");
    fs::write(task_dir.join("repo/answer.txt"), "42\n").unwrap();
    fs::write(task_dir.join("repo/check.sh"), "true\n").unwrap();
    let dry = run::dry_run(&fixture.task(), &fixture.options()).unwrap();
    assert!(!dry.ok());
    assert_eq!(dry.problems.len(), 2, "{:?}", dry.problems);
}

#[test]
fn results_append_and_report() {
    let fixture = Fixture::new();
    let results = fixture.root.join("out/results.jsonl");
    let pass = fixture.run("echo 42 > answer.txt");
    let fail = fixture.run("true");
    run::append(&results, &pass).unwrap();
    run::append(&results, &fail).unwrap();
    fs::write(
        &results,
        fs::read_to_string(&results).unwrap() + "not json\n",
    )
    .unwrap();
    let (records, bad) = report::load(&[results.as_path()]).unwrap();
    assert_eq!((records.len(), bad), (2, 1));
    assert_eq!(records[0], pass);
    let table = report::render(&records);
    assert!(table.contains("| fake | 2 | 1 | 0.75 |"), "{table}");
    assert!(table.contains("| 01-answer | 1/2 (0.75) |"), "{table}");
}

#[test]
fn task_selection() {
    let fixture = Fixture::new();
    let tasks = || task::load_all(&fixture.root.join("tasks")).unwrap();
    assert_eq!(task::select(tasks(), &["1".into()]).unwrap().len(), 1);
    assert_eq!(
        task::select(tasks(), &["01-answer".into(), "01".into()])
            .unwrap()
            .len(),
        1
    );
    assert_eq!(task::select(tasks(), &[]).unwrap().len(), 1);
    assert!(task::select(tasks(), &["2".into()]).is_err());
    assert!(task::select(tasks(), &["answer".into()]).is_err());
}

/// Runs a fake agent that copies the reference solution into its work copy
/// on every real task, through the full runner and Cargo checks. Slow (it
/// builds each task), so it runs only with `--ignored`.
#[test]
#[ignore]
fn real_tasks_pass_with_a_solution_copying_agent() {
    let tasks_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tasks");
    let scratch = fsutil::fresh_dir(Path::new(env!("CARGO_TARGET_TMPDIR")), "real").unwrap();
    let options = Options {
        work_root: scratch.join("work"),
        out_dir: scratch.join("out"),
        timeout: None,
        keep: false,
    };
    for task in task::load_all(&tasks_dir).unwrap() {
        let agent = Agent::Custom {
            label: "copy-solution".into(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "cp -R \"$0\"/. .".into(),
                task.solution().display().to_string(),
            ],
        };
        let record = run::run_task(&task, &agent, &options).unwrap();
        assert!(
            record.pass && record.score == 1.0,
            "{}: {}",
            task.id,
            record.notes
        );
        assert!(!record.tampered, "{}", task.id);
    }
    let _ = fs::remove_dir_all(&scratch);
}
