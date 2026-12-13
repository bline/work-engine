use super::*;
use crate::subject_binding::verify_controlled_review_subject;

// This fixture consumes the original disposable execution's five exact archive
// members and reconstructs only its Git objects. It never calls the Cargo
// runner, opens real Campaign custody, or issues native review admission.
#[test]
#[ignore = "requires the exact retained disposable Gate A fixture and reconstructed Git objects"]
fn retained_disposable_gate_a_to_native_subject() {
    let fixture = PathBuf::from(std::env::var_os("WE_A11_OFFLINE_REPLAY").unwrap());
    let archive = fixture.join("archive");
    let result = fs::read(archive.join("gate-a-result.json")).unwrap();
    const RESULT_SHA: &str = "8b504cbe97cfbb76dc9a01b90bcbdcbe7c54a35af6008a0cebac9102b2e963a7";
    assert_eq!(raw_sha256(&result), RESULT_SHA);
    let body: Value = serde_json::from_slice(&result).unwrap();
    let key: ControlledAttemptKey = serde_json::from_value(body["attempt"].clone()).unwrap();
    let dir = File::open(archive).unwrap();
    let artifacts = AttemptFiles {
        uid: dir.metadata().unwrap().uid(),
        dir,
        key: key.clone(),
    };
    let pins = ControlledExportPins {
        repository: fixture.join("objects.git"),
        attempt: key,
        cargo_policy_sha256: "2790f642f64c10abe96b6ffcdd22c8433e9f65a04e1d74459fbeb2d369b592f3"
            .into(),
    };
    let gate = check_gate_a(&pins, &artifacts).unwrap();
    let export = materialize_controlled_export(&pins, gate).unwrap();
    assert_eq!(export.commit(), "9f057d043adc4a5a07f52c63191fb861441830e0");
    assert_eq!(export.tree(), "f7f5e7057a716ca451c0f66c665bdd9d274453ba");
    assert_eq!(export.gate_a_digest(), RESULT_SHA);
    retain_export(&pins.repository, export.commit()).unwrap();
    let candidate = fixture.join("native-review-candidate");
    stage_review_checkout(&pins.repository, &export, &candidate).unwrap();
    let subject = verify_controlled_review_subject(&candidate, &export).unwrap();
    assert_eq!(subject.candidate().commit, export.commit());
    assert_eq!(subject.candidate().tree, export.tree());
    assert_eq!(
        subject.candidate().patch_identity,
        export.task_patch_digest()
    );
    assert_eq!(subject.export_receipt()["gateASha256"], RESULT_SHA);
    assert_eq!(subject.profile()["subject"], *subject.export_receipt());
    assert!(
        subject.profile()["changes"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    eprintln!(
        "disposable Gate A sha256 {RESULT_SHA}; native subject {} profile digest {}",
        export.commit(),
        subject.profile_digest()
    );
    // Readback must refuse after changes even with the same selected commit.
    fs::write(candidate.join("lib.rs"), b"not the frozen source\n").unwrap();
    assert!(verify_controlled_review_subject(&candidate, &export).is_err());
}
