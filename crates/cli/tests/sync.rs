//! `shunya sync` and `shunya resolve`: bringing a workspace up to date without ever
//! discarding local work.

mod common;

use std::time::Duration;

use common::{Ws, head, seed, strings};
use serde_json::Value;
use shunya_server::testing::TestServer;

/// Two workspaces tracking `src` at revision 1.
async fn two_workspaces(server: &TestServer, files: &[(&str, &str)]) -> (Ws, Ws) {
    seed(server, files).await;
    let one = Ws::init(&server.url);
    let two = Ws::init(&server.url);
    one.ok(&["add", "src"]);
    two.ok(&["add", "src"]);
    (one, two)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_applies_upstream_edits_additions_and_deletions() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(
        &server,
        &[
            ("src/a.txt", "a1"),
            ("src/b.txt", "b1"),
            ("src/old/c.txt", "c1"),
            ("docs/d.md", "d1"),
        ],
    )
    .await;
    one.write("src/a.txt", "a2");
    one.write("src/new/e.txt", "e1");
    std::fs::remove_file(one.path("src/b.txt")).unwrap();
    std::fs::remove_dir_all(one.path("src/old")).unwrap();
    one.ok(&["commit", "-m", "upstream"]);
    // A change outside the tracked paths is not fetched.
    let three = Ws::init(&server.url);
    three.ok(&["add", "docs"]);
    three.write("docs/d.md", "d2");
    three.ok(&["commit", "-m", "docs"]);

    let synced = two.json(&["sync"]);
    assert_eq!(synced["from"], 1);
    assert_eq!(synced["rev"], 3);
    assert_eq!(
        strings(&synced["updated"]),
        ["src/a.txt", "src/b.txt", "src/new/e.txt", "src/old/c.txt"]
    );
    assert_eq!(strings(&synced["conflicted"]), Vec::<String>::new());
    assert_eq!(two.files(), ["src/a.txt", "src/new/e.txt"]);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a2"));
    assert!(!two.path("src/old").exists(), "emptied directories go too");
    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 3);
    assert_eq!(strings(&status["modified"]), Vec::<String>::new());

    // Nothing new: a second sync changes nothing.
    let again = two.json(&["sync"]);
    assert_eq!(again["rev"], 3);
    assert_eq!(strings(&again["updated"]), Vec::<String>::new());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_same_edit_on_both_sides_is_clean() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    one.write("src/a.txt", "same");
    std::fs::remove_file(one.path("src/b.txt")).unwrap();
    one.ok(&["commit", "-m", "upstream"]);
    two.write("src/a.txt", "same");
    std::fs::remove_file(two.path("src/b.txt")).unwrap();

    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["updated"]), Vec::<String>::new());
    assert_eq!(strings(&synced["conflicted"]), Vec::<String>::new());
    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 2);
    assert_eq!(strings(&status["modified"]), Vec::<String>::new());
    assert_eq!(strings(&status["deleted"]), Vec::<String>::new());
    assert!(
        two.fails(&["commit", "-m", "x"])
            .contains("nothing to commit")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_on_both_sides_keep_the_local_file_and_save_theirs() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    one.write("src/a.txt", "a-upstream");
    one.write("src/b.txt", "b-upstream");
    one.ok(&["commit", "-m", "upstream"]);
    two.write("src/a.txt", "a-local");

    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["updated"]), ["src/b.txt"]);
    assert_eq!(strings(&synced["conflicted"]), ["src/a.txt"]);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-local"));
    assert_eq!(
        two.read("src/a.txt.shunya-theirs").as_deref(),
        Some("a-upstream")
    );
    assert_eq!(two.read("src/b.txt").as_deref(), Some("b-upstream"));

    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 2);
    assert_eq!(strings(&status["conflicted"]), ["src/a.txt"]);
    // The saved copy is not a change of ours.
    assert_eq!(strings(&status["added"]), Vec::<String>::new());
    assert_eq!(strings(&status["modified"]), ["src/a.txt"]);
    let text = two.ok(&["status"]);
    assert!(
        text.contains("C src/a.txt (upstream version in src/a.txt.shunya-theirs)"),
        "{text}"
    );

    let refused = two.fails(&["commit", "-m", "mine"]);
    assert!(
        refused.contains("conflicted") && refused.contains("src/a.txt"),
        "{refused}"
    );
    assert_eq!(head(&server).await, 2);
    assert!(
        two.fails(&["resolve", "src/b.txt"])
            .contains("not conflicted")
    );

    // Merge by hand, resolve, commit: the result lands on top of upstream.
    two.write("src/a.txt", "a-merged");
    let resolved = two.json(&["resolve", "src/a.txt"]);
    assert_eq!(strings(&resolved["resolved"]), ["src/a.txt"]);
    assert!(!two.path("src/a.txt.shunya-theirs").exists());
    assert_eq!(two.json(&["commit", "-m", "merged"])["rev"], 3);
    one.ok(&["sync"]);
    assert_eq!(one.read("src/a.txt").as_deref(), Some("a-merged"));
    assert_eq!(one.files(), ["src/a.txt", "src/b.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saved_copies_are_never_committed() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1")]).await;
    one.write("src/a.txt", "a-upstream");
    one.ok(&["commit", "-m", "upstream"]);
    two.write("src/a.txt", "a-local");
    two.ok(&["sync"]);
    // Resolving keeps whatever is on disk, even after the copy is edited or a stray one made.
    two.ok(&["resolve", "src"]);
    two.write("src/stray.shunya-theirs", "never sent");
    two.write("src/x.shunya-theirs/y.txt", "never sent");
    let commit = two.json(&["commit", "-m", "mine"]);
    let rev = commit["rev"].as_u64().unwrap();
    let log = two.json(&["log"]);
    let paths = strings(&log["entries"][0]["paths"]);
    assert_eq!(log["entries"][0]["rev"], rev);
    assert_eq!(paths, ["src/a.txt"]);
    one.ok(&["sync"]);
    assert_eq!(one.files(), ["src/a.txt"]);
    assert_eq!(one.read("src/a.txt").as_deref(), Some("a-local"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_against_delete_conflicts_both_ways() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    // Upstream deletes a and edits b; locally a is edited and b deleted.
    std::fs::remove_file(one.path("src/a.txt")).unwrap();
    one.write("src/b.txt", "b-upstream");
    one.ok(&["commit", "-m", "upstream"]);
    two.write("src/a.txt", "a-local");
    std::fs::remove_file(two.path("src/b.txt")).unwrap();

    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["conflicted"]), ["src/a.txt", "src/b.txt"]);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-local"));
    // Nothing to save for a file upstream deleted.
    assert!(!two.path("src/a.txt.shunya-theirs").exists());
    // The local deletion stands; upstream's edit is saved beside it.
    assert!(!two.path("src/b.txt").exists());
    assert_eq!(
        two.read("src/b.txt.shunya-theirs").as_deref(),
        Some("b-upstream")
    );
    let text = two.ok(&["status"]);
    assert!(text.contains("C src/a.txt (deleted upstream)"), "{text}");

    // Keeping both local sides: a comes back, b goes.
    two.ok(&["resolve", "src/a.txt", "src/b.txt"]);
    let status = two.json(&["status"]);
    assert_eq!(strings(&status["added"]), ["src/a.txt"]);
    assert_eq!(strings(&status["deleted"]), ["src/b.txt"]);
    two.ok(&["commit", "-m", "mine"]);
    one.ok(&["sync"]);
    assert_eq!(one.files(), ["src/a.txt"]);
    assert_eq!(one.read("src/a.txt").as_deref(), Some("a-local"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_where_upstream_has_a_directory_conflicts() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/keep.txt", "k")]).await;
    // Upstream: src/x is a directory, src/y a file. Locally the other way round.
    one.write("src/x/inner.txt", "upstream inner");
    one.write("src/y", "upstream y");
    one.ok(&["commit", "-m", "upstream"]);
    two.write("src/x", "local x");
    two.write("src/y/inner.txt", "local inner");

    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["conflicted"]), ["src/x/inner.txt", "src/y"]);
    assert_eq!(strings(&synced["updated"]), Vec::<String>::new());
    assert_eq!(two.read("src/x").as_deref(), Some("local x"));
    assert_eq!(two.read("src/y/inner.txt").as_deref(), Some("local inner"));
    // A directory cannot be made below a file, so the copy goes beside it.
    assert_eq!(
        two.read("src/x.shunya-theirs/inner.txt").as_deref(),
        Some("upstream inner")
    );
    assert_eq!(
        two.read("src/y.shunya-theirs").as_deref(),
        Some("upstream y")
    );

    two.ok(&["resolve", "src"]);
    assert!(!two.path("src/x.shunya-theirs").exists());
    assert!(!two.path("src/y.shunya-theirs").exists());
    let status = two.json(&["status"]);
    assert_eq!(strings(&status["added"]), ["src/x", "src/y/inner.txt"]);
    assert_eq!(strings(&status["deleted"]), ["src/x/inner.txt", "src/y"]);
    two.ok(&["commit", "-m", "mine"]);
    one.ok(&["sync"]);
    assert_eq!(one.files(), ["src/keep.txt", "src/x", "src/y/inner.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upstream_change_after_sync_is_rejected_by_the_server() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1")]).await;
    one.write("src/a.txt", "a2");
    one.ok(&["commit", "-m", "first"]);
    two.write("src/a.txt", "a-local");
    two.ok(&["sync"]);
    two.write("src/a.txt", "a-merged");
    two.ok(&["resolve", "src/a.txt"]);
    // Another change lands between the sync and the commit.
    one.write("src/a.txt", "a3");
    one.ok(&["commit", "-m", "second"]);

    let refused = two.fails(&["commit", "-m", "mine"]);
    assert!(
        refused.contains("src/a.txt (changed in revision 3)"),
        "{refused}"
    );
    assert_eq!(head(&server).await, 3);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-merged"));
    // Sync again, settle again, and it goes in.
    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["conflicted"]), ["src/a.txt"]);
    assert_eq!(two.read("src/a.txt.shunya-theirs").as_deref(), Some("a3"));
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-merged"));
    two.ok(&["resolve", "src/a.txt"]);
    assert_eq!(two.json(&["commit", "-m", "mine"])["rev"], 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_later_sync_updates_or_clears_an_open_conflict() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1")]).await;
    one.write("src/a.txt", "a2");
    one.ok(&["commit", "-m", "2"]);
    two.write("src/a.txt", "a-local");
    two.ok(&["sync"]);
    // Copying theirs over ours does not settle the conflict by itself...
    two.write("src/a.txt", "a2");
    one.write("src/a.txt", "a3");
    one.ok(&["commit", "-m", "3"]);
    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["conflicted"]), ["src/a.txt"]);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a2"), "kept");
    assert_eq!(two.read("src/a.txt.shunya-theirs").as_deref(), Some("a3"));
    // ...but once the local file matches upstream there is nothing left to resolve.
    two.write("src/a.txt", "a4");
    one.write("src/a.txt", "a4");
    one.ok(&["commit", "-m", "4"]);
    let synced = two.json(&["sync"]);
    assert_eq!(strings(&synced["conflicted"]), Vec::<String>::new());
    assert!(!two.path("src/a.txt.shunya-theirs").exists());
    assert_eq!(two.json(&["status"])["base_rev"], 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_moves_a_workspace_that_could_not_follow_its_own_commit() {
    let server = TestServer::start().await;
    let (one, two) = two_workspaces(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    one.write("src/new.txt", "from one");
    one.ok(&["commit", "-m", "one"]);
    // Something that is not a file stands where revision 2 put src/new.txt.
    std::fs::create_dir(two.path("src/new.txt")).unwrap();
    two.write("src/b.txt", "b-from-two");
    let committed = two.json(&["commit", "-m", "two"]);
    assert_eq!(committed["rev"], 3);
    assert_eq!(committed["needs_sync"], true);

    let synced = two.json(&["sync"]);
    assert_eq!(synced["from"], 1);
    assert_eq!(synced["rev"], 3);
    // Our own commit's file is already in place.
    assert_eq!(strings(&synced["updated"]), Vec::<String>::new());
    assert_eq!(strings(&synced["conflicted"]), ["src/new.txt"]);
    assert!(two.path("src/new.txt").is_dir(), "nothing was overwritten");
    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 3);
    assert_eq!(status["needs_sync"], Value::Null);

    // Take upstream's file after all.
    std::fs::remove_dir(two.path("src/new.txt")).unwrap();
    std::fs::rename(
        two.path("src/new.txt.shunya-theirs"),
        two.path("src/new.txt"),
    )
    .unwrap();
    two.ok(&["resolve", "src/new.txt"]);
    let status = two.json(&["status"]);
    assert_eq!(strings(&status["modified"]), Vec::<String>::new());
    assert_eq!(strings(&status["deleted"]), Vec::<String>::new());
    assert_eq!(strings(&status["conflicted"]), Vec::<String>::new());
    two.write("src/a.txt", "a2");
    assert_eq!(two.json(&["commit", "-m", "more"])["rev"], 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_sync_loses_nothing_and_can_run_again() {
    let server = TestServer::start().await;
    let mut files: Vec<(String, String)> = (0..300)
        .map(|i| (format!("src/f{i:03}.txt"), format!("v1 {i}")))
        .collect();
    let seed_files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    seed(&server, &seed_files).await;
    let one = Ws::init(&server.url);
    one.ok(&["add", "src"]);

    let mut partial_kills = 0;
    for round in 0..6u64 {
        let two = Ws::init(&server.url);
        // Pin the second workspace at this revision, then change everything upstream.
        two.ok(&["add", "src"]);
        for (i, (path, content)) in files.iter_mut().enumerate() {
            *content = format!("v{} {i}", round + 2);
            one.write(path, content);
        }
        one.ok(&["commit", "-m", "everything"]);
        // Every third file has a local edit that must survive.
        let local: Vec<usize> = (0..files.len()).filter(|i| i % 3 == 0).collect();
        for &i in &local {
            two.write(&files[i].0, &format!("local {i}"));
        }

        // Kill sync at later and later moments until one finishes, checking after each
        // kill that no local edit was touched. Some kills land between file writes.
        let mut delay = Duration::from_millis(round * 3);
        loop {
            let mut child = two.command(&["sync", "--json"]).spawn().unwrap();
            tokio::time::sleep(delay).await;
            let finished = child.try_wait().unwrap().is_some();
            let _ = child.kill();
            let _ = child.wait();
            for &i in &local {
                let expected = format!("local {i}");
                assert_eq!(
                    two.read(&files[i].0).as_deref(),
                    Some(expected.as_str()),
                    "round {round}: a killed sync touched a local edit"
                );
            }
            let applied = files
                .iter()
                .enumerate()
                .filter(|(i, (p, c))| i % 3 != 0 && two.read(p).as_deref() == Some(c.as_str()))
                .count();
            if applied > 0 && applied < files.len() - local.len() {
                partial_kills += 1;
            }
            if finished {
                break;
            }
            delay += Duration::from_millis(20);
        }
        let synced = two.json(&["sync"]);
        assert_eq!(
            strings(&synced["conflicted"]).len(),
            local.len(),
            "round {round}"
        );
        for (i, (path, content)) in files.iter().enumerate() {
            if i % 3 == 0 {
                assert_eq!(two.read(path), Some(format!("local {i}")));
                assert_eq!(
                    two.read(&format!("{path}.shunya-theirs")).as_deref(),
                    Some(content.as_str())
                );
            } else {
                assert_eq!(two.read(path).as_deref(), Some(content.as_str()));
            }
        }
        assert_eq!(two.json(&["status"])["base_rev"], head(&server).await);
    }
    eprintln!("syncs killed between file writes: {partial_kills}");
}
