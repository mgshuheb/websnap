//! Update channels: an installation following a signed reference in a
//! `file://` bucket. Runs on every platform, Windows included.

mod common;

use std::fs;

use common::*;
use websnap_core::bucket::{self, DirBucket};
use websnap_core::channel::{Channel, resolve_asset};
use websnap_core::release::ReleaseOptions;
use websnap_core::sign::{SecretKey, TrustPolicy};
use websnap_core::{ErrorKind, ObjectId, PackOptions, Store, create_snapshot};

struct Publisher {
    store: Store,
    bucket: DirBucket,
    key: std::sync::Arc<SecretKey>,
}

impl Publisher {
    /// Packs `dir` and publishes it as `stable` with a signed snapshot and
    /// release statement, or with neither if `sign` is false.
    fn release(&self, dir: &std::path::Path, sign: bool) -> ObjectId {
        let (m, _) = create_snapshot(&self.store, dir, &PackOptions::default()).unwrap();
        let id = m.snapshot_id();
        if sign {
            let mut d = self.store.get_descriptor(&id).unwrap();
            d.signatures.push(self.key.sign(&id));
            self.store.put_descriptor(&d).unwrap();
        }
        let release =
            ReleaseOptions { keys: sign.then(|| self.key.clone()).into_iter().collect(), ..Default::default() };
        bucket::publish(&self.store, &self.bucket, &id, Some("stable"), &release).unwrap();
        id
    }
}

#[test]
fn an_installation_follows_signed_releases() {
    let t = TempDir::new("channel");
    let p = Publisher {
        store: store_at(&t.join("publisher")),
        bucket: DirBucket::new(t.join("bucket")),
        key: SecretKey::generate().unwrap().into(),
    };
    let url = url::Url::from_directory_path(t.join("bucket")).unwrap().to_string();
    let trust = || TrustPolicy::from_specs(&[p.key.public().to_string()], true).unwrap();
    let channel = Channel::open(&url, Some("stable"), t.join("app-data/updates"), trust()).unwrap();

    // Nothing installed yet: the application uses the files it shipped with.
    assert_eq!(channel.current().unwrap(), None);

    sample_app(&t.join("v1"), 1);
    let v1 = p.release(&t.join("v1"), true);
    let reference = t.join("bucket/refs/stable.snap.json");
    let v1_reference = fs::read(&reference).unwrap();
    assert_eq!(channel.check_for_update().unwrap(), Some(v1));
    let u = channel.update().unwrap().expect("v1 is installed");
    assert_eq!(u.snapshot, v1);
    let r1 = channel.current().unwrap().unwrap();
    assert_eq!(r1.snapshot, v1);
    assert_eq!(scan_id(&r1.dir), v1);
    assert_eq!(resolve_asset(&r1.dir, "/"), Some(r1.dir.join("index.html")));
    assert!(channel.update().unwrap().is_none(), "already current");
    assert_eq!(channel.check_for_update().unwrap(), None);

    // One changed file: a small download, and the running release stays.
    sample_app(&t.join("v2"), 1);
    fs::write(t.join("v2/index.html"), "<h1>v2</h1>").unwrap();
    let v2 = p.release(&t.join("v2"), true);
    let u = channel.update().unwrap().unwrap();
    let fetched = u.fetched.unwrap();
    assert!(fetched.payload_bytes < 4096, "{fetched:?}");
    assert_eq!(channel.current().unwrap().unwrap().snapshot, v2);
    assert!(r1.dir.is_dir(), "the release the application may still run from is kept");

    // Whoever can write the bucket cannot serve the older signed release
    // again: its statement's sequence is lower than the accepted one.
    let v2_reference = fs::read(&reference).unwrap();
    fs::write(&reference, &v1_reference).unwrap();
    let e = channel.update().unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication, "{e}");
    assert!(e.to_string().contains("rollback"), "{e}");
    assert_eq!(channel.current().unwrap().unwrap().snapshot, v2);
    fs::write(&reference, &v2_reference).unwrap();

    // Back to v1 without the network.
    assert_eq!(channel.rollback().unwrap().snapshot, v1);
    assert_eq!(channel.current().unwrap().unwrap().snapshot, v1);
    assert_eq!(channel.update().unwrap().unwrap().snapshot, v2);

    // An unsigned release is refused before anything is fetched.
    sample_app(&t.join("v3"), 3);
    p.release(&t.join("v3"), false);
    let e = channel.update().unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication, "{e}");
    assert_eq!(channel.current().unwrap().unwrap().snapshot, v2);

    // A signed release whose objects were altered in the bucket fails
    // verification and is not activated.
    fs::write(t.join("v3/index.html"), "<h1>v4</h1>").unwrap();
    let (m4, _) = create_snapshot(&p.store, &t.join("v3"), &PackOptions::default()).unwrap();
    // The one object no earlier release has: the new index.html.
    let known: Vec<ObjectId> = [v1, v2]
        .iter()
        .flat_map(|id| {
            let d = p.store.get_descriptor(id).unwrap();
            p.store.get_manifest(&d.manifest).unwrap().unique_blobs().into_iter().map(|(b, _)| b)
        })
        .collect();
    let (blob, _) = m4.unique_blobs().into_iter().find(|(b, _)| !known.contains(b)).unwrap();
    let v4 = p.release(&t.join("v3"), true);
    assert_eq!(v4, m4.snapshot_id());
    let hex = blob.to_hex();
    let object = t.join(&format!("bucket/objects/{}/{hex}", &hex[..2]));
    assert!(object.is_file());
    fs::write(&object, b"tampered").unwrap();
    let e = channel.update().unwrap_err();
    assert!(matches!(e.kind(), ErrorKind::Integrity | ErrorKind::Protocol), "{e}");
    assert_eq!(channel.current().unwrap().unwrap().snapshot, v2);

    // Only the current release and the one before it are kept.
    let releases = fs::read_dir(t.join("app-data/updates/releases"))
        .unwrap()
        .filter_map(|e| ObjectId::from_hex(e.unwrap().file_name().to_str()?))
        .count();
    assert!(releases <= 2, "{releases} release directories kept");
}

#[test]
fn channels_refuse_unsigned_policies_and_other_sources() {
    let key = SecretKey::generate().unwrap();
    let lax = TrustPolicy::from_specs(&[key.public().to_string()], false).unwrap();
    assert_eq!(Channel::open("file:///srv/u", Some("stable"), "x", lax).err().unwrap().kind(), ErrorKind::InvalidInput);
    let strict = || TrustPolicy::from_specs(&[key.public().to_string()], true).unwrap();
    for bad in ["/srv/updates", "ssh://host/srv", "https://host/app.snap"] {
        let e = Channel::open(bad, Some("stable"), "x", strict()).err().unwrap();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{bad}: {e}");
    }
    let e = Channel::open("file:///srv/u", None, "x", strict()).err().unwrap();
    assert!(e.to_string().contains("reference"), "{e}");
}
