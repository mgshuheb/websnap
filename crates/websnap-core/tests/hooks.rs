#![cfg(unix)]

mod common;

use std::fs;
use std::sync::Arc;

use common::*;
use websnap_core::deploy::ReleaseRoot;
use websnap_core::hooks::Hooks;
use websnap_core::store::Access;
use websnap_core::sync::{self, ReceiveOptions};
use websnap_core::{ErrorKind, ObjectId, PackOptions, Store, StoreOptions, create_snapshot};

struct Site {
    t: TempDir,
    src: Store,
    dst: Store,
    ids: Vec<ObjectId>,
}

fn site(name: &str, versions: u32) -> Site {
    let t = TempDir::new(name);
    let src = store_at(&t.join("src"));
    fs::create_dir_all(t.join("site")).unwrap();
    let dst = ReleaseRoot::new(t.join("site"))
        .open_store(Access::Shared, StoreOptions { durable: false, ..Default::default() })
        .unwrap();
    let ids = (1..=versions)
        .map(|v| {
            let dir = t.join(&format!("v{v}"));
            sample_app(&dir, v);
            create_snapshot(&src, &dir, &PackOptions::default()).unwrap().0.snapshot_id()
        })
        .collect();
    Site { t, src, dst, ids }
}

/// Hooks that append `<event> <snapshot> <previous> <rollback-from>` to a log
/// and check the release directory they are given, plus `extra`.
fn hooks(s: &Site, extra: &str) -> Arc<Hooks> {
    let log = s.t.join("hooks.log");
    let record = |event: &str| {
        format!(
            "[[{event}]]\ncommand = [\"sh\", \"-c\", 'test -f \"$WEBSNAP_RELEASE/index.html\" && \
             test \"$PWD\" = \"$WEBSNAP_ROOT\" && echo \"$WEBSNAP_EVENT $WEBSNAP_SNAPSHOT $WEBSNAP_PREVIOUS \
             $WEBSNAP_ROLLBACK_FROM\" >> \"$1\"', \"sh\", \"{}\"]\n",
            log.display()
        )
    };
    let text = format!("{}{}{extra}", record("before_activate"), record("after_activate"));
    Arc::new(Hooks::parse(&text).unwrap())
}

fn log(s: &Site) -> Vec<String> {
    fs::read_to_string(s.t.join("hooks.log")).unwrap_or_default().lines().map(|l| l.trim_end().to_string()).collect()
}

fn root(s: &Site, h: Arc<Hooks>) -> ReleaseRoot {
    ReleaseRoot::new(s.t.join("site")).with_hooks(Some(h))
}

#[test]
fn hooks_run_around_each_change_of_release() {
    let s = site("hooks-order", 2);
    let opts =
        ReceiveOptions { release_root: Some(s.t.join("site")), hooks: Some(hooks(&s, "")), ..Default::default() };
    let (a, b) = (s.ids[0], s.ids[1]);
    sync::push_local(&s.src, &s.dst, &a, &opts, true).unwrap();
    sync::push_local(&s.src, &s.dst, &b, &opts, true).unwrap();
    // Activating the current release again changes nothing and runs nothing.
    sync::push_local(&s.src, &s.dst, &b, &opts, true).unwrap();
    // A rollback reuses the release directory and still runs the hooks.
    root(&s, hooks(&s, "")).activate(&s.dst, &a, false).unwrap();
    assert_eq!(
        log(&s),
        [
            format!("before_activate {a}"),
            format!("after_activate {a}"),
            format!("before_activate {b} {a}"),
            format!("after_activate {b} {a}"),
            format!("before_activate {a} {b}"),
            format!("after_activate {a} {b}"),
        ]
    );
}

#[test]
fn a_failed_before_hook_keeps_the_current_release() {
    let s = site("hooks-before", 2);
    let r = root(&s, hooks(&s, "[[before_activate]]\ncommand = [\"false\"]\n"));
    let plain = ReleaseRoot::new(s.t.join("site"));
    sync::push_local(&s.src, &s.dst, &s.ids[1], &ReceiveOptions::default(), false).unwrap();
    sync::push_local(&s.src, &s.dst, &s.ids[0], &ReceiveOptions::default(), false).unwrap();
    plain.activate(&s.dst, &s.ids[0], false).unwrap();

    let e = r.activate(&s.dst, &s.ids[1], false).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Hook);
    assert!(e.to_string().contains("before_activate hook `false` failed"), "{e}");
    assert_eq!(plain.current().unwrap(), Some(s.ids[0]));
    // The checked release stays built, but no after hook ran.
    assert!(plain.release_dir(&s.ids[1]).is_dir());
    assert!(log(&s).iter().all(|l| !l.starts_with("after_activate")), "{:?}", log(&s));
}

#[test]
fn after_hook_failures_follow_their_policy() {
    let s = site("hooks-after", 3);
    let (a, b, c) = (s.ids[0], s.ids[1], s.ids[2]);
    for id in &s.ids {
        sync::push_local(&s.src, &s.dst, id, &ReceiveOptions::default(), false).unwrap();
    }
    let plain = ReleaseRoot::new(s.t.join("site"));
    plain.activate(&s.dst, &a, false).unwrap();

    // ignore: the activation succeeds.
    let r = root(&s, hooks(&s, "[[after_activate]]\ncommand = [\"false\"]\non_failure = \"ignore\"\n"));
    r.activate(&s.dst, &b, false).unwrap();
    assert_eq!(plain.current().unwrap(), Some(b));

    // fail (the default): the new release stays active, the command fails.
    let r = root(&s, hooks(&s, "[[after_activate]]\ncommand = [\"false\"]\n"));
    let e = r.activate(&s.dst, &c, false).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Hook);
    assert_eq!(plain.current().unwrap(), Some(c));

    // rollback: the previous release is active again and the hooks ran for it.
    fs::remove_file(s.t.join("hooks.log")).unwrap();
    let r = root(
        &s,
        hooks(
            &s,
            "[[after_activate]]\ncommand = [\"sh\", \"-c\", \"test -n \\\"$WEBSNAP_ROLLBACK_FROM\\\"\"]\non_failure = \"rollback\"\n",
        ),
    );
    let e = r.activate(&s.dst, &b, false).unwrap_err();
    assert!(e.to_string().contains(&format!("rolled back to {c}")), "{e}");
    assert_eq!(plain.current().unwrap(), Some(c));
    assert_eq!(plain.previous_release().unwrap(), Some(b));
    assert_eq!(
        log(&s),
        [format!("before_activate {b} {c}"), format!("after_activate {b} {c}"), format!("after_activate {c} {b} {b}")]
    );
    assert_eq!(scan_id(&s.t.join("site/current")), c);
}

#[test]
fn hook_failures_reach_the_pushing_side() {
    let s = site("hooks-remote", 1);
    let opts = ReceiveOptions {
        release_root: Some(s.t.join("site")),
        hooks: Some(Arc::new(Hooks::parse("[[after_activate]]\ncommand = [\"false\"]\n").unwrap())),
        ..Default::default()
    };
    let e = sync::push_local(&s.src, &s.dst, &s.ids[0], &opts, true).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Hook, "{e}");
    assert!(e.to_string().contains("after_activate hook `false` failed"), "{e}");
}

#[test]
fn a_release_whose_hooks_failed_is_quarantined() {
    use websnap_core::bucket::{self, DirBucket};
    use websnap_core::sign::TrustPolicy;
    let s = site("hooks-quarantine", 3);
    let b = DirBucket::new(s.t.join("bucket"));
    let publish = |id: &ObjectId| bucket::publish(&s.src, &b, id, Some("main"), &Default::default()).unwrap();
    // Fails whenever the second release is about to go live.
    let check =
        format!("[[before_activate]]\ncommand = [\"sh\", \"-c\", 'test \"$WEBSNAP_SNAPSHOT\" != {}']\n", s.ids[1]);
    let r = root(&s, hooks(&s, &check));
    let update = || bucket::update_release(&r, &s.dst, &b, "refs/main.snap.json", None, None, &TrustPolicy::default());

    publish(&s.ids[0]);
    update().unwrap();
    publish(&s.ids[1]);
    let e = update().unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Hook);
    let q = r.quarantined().unwrap().expect("quarantined");
    assert_eq!(q.snapshot, s.ids[1]);
    let runs = log(&s).len();

    // Later rounds skip it without running hooks again.
    let e = update().unwrap_err();
    assert!(e.to_string().contains("quarantined"), "{e}");
    assert_eq!(log(&s).len(), runs);
    assert_eq!(r.current().unwrap(), Some(s.ids[0]));

    // Released, it is tried (and fails) again.
    r.release_quarantine().unwrap();
    assert!(!update().unwrap_err().to_string().contains("quarantined"));
    assert!(log(&s).len() > runs);

    // A new release goes through and clears the quarantine.
    publish(&s.ids[2]);
    assert!(update().unwrap().changed);
    assert_eq!(r.current().unwrap(), Some(s.ids[2]));
    assert_eq!(r.quarantined().unwrap(), None);
}
