//! Explicit offline RP0 check on a fresh checkout of the retained disposable export.
//! Does not open Campaign custody, run Gate A, or issue review admission.

use std::{env, fs, path::PathBuf};

use review_execution_evidence::claude::{CandidateBoundary, PinnedProgram, TrustedRp0Profile};

const TREE: &str = "f7f5e7057a716ca451c0f66c665bdd9d274453ba";

#[test]
#[ignore = "requires a fresh private checkout of the retained disposable export and pinned local tools"]
fn retained_export_rp0_bound_and_reopened() {
    let root = PathBuf::from(env::var_os("WE_A11_RP0_ROOT").unwrap());
    let candidate = root.join("candidate");
    let boundary_root = root.join("boundary");
    let pin = |name: &str| {
        let path = env::var_os(format!("WE_A11_RP0_{name}")).unwrap();
        let sha = env::var(format!("WE_A11_RP0_{name}_SHA")).unwrap();
        PinnedProgram::load(path, &sha).unwrap()
    };
    let profile =
        TrustedRp0Profile::load(pin("BWRAP"), pin("CBM"), pin("LAUNCHER"), pin("CLIENT")).unwrap();
    let (boundary, manifest) = CandidateBoundary::prepare_selected(
        profile.clone(),
        &candidate,
        &boundary_root,
        "a11_retained_gate_a_export",
        TREE,
    )
    .unwrap()
    .publish_manifest()
    .unwrap();
    boundary.verify_frozen().unwrap();
    let reopened =
        CandidateBoundary::open_frozen(profile.clone(), &candidate, &boundary_root, &manifest)
            .unwrap();
    assert_eq!(
        reopened.index().store_sha256(),
        boundary.index().store_sha256()
    );
    eprintln!(
        "tree={TREE} boundary={manifest} store={}",
        reopened.index().store_sha256()
    );

    let source = candidate.join("lib.rs");
    let original = fs::read(&source).unwrap();
    fs::write(&source, b"pub fn different_from_retained_export() {}\n").unwrap();
    let crossed = CandidateBoundary::open_frozen(profile, &candidate, &boundary_root, &manifest);
    fs::write(&source, original).unwrap();
    assert!(crossed.is_err(), "accepted changed source at the same HEAD");
}
