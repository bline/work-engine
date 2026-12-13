use super::*;
use slice_campaign::controlled_builder_admission::direct_runc::BASE;
use crate::Artifact;
use crate::pi_docker::{
    Tree,
    coding::{
        hosted::{HostedRoute, HostedRoutes},
        provider::LaneInputs,
    },
};

const DESCRIPTOR_BYTES: &[u8] = br#"{"payers":{"chatgpt-subscription":{"kind":"chatgpt-pi-auth","path":"/var/lib/work-engine/direct-runc/a11-chatgpt-codex-owner/auth.json"}},"schema":"work-engine.pi-hosted-credentials.v1"}"#;
const CA: &[u8] = include_bytes!("../../../../testdata/one-init-tls/fixture-ca.der");

fn inputs() -> (Value, ProviderPlan) {
    let artifact = Artifact {
        path: "/fixture/public".into(),
        sha256: CATALOG.into(),
    };
    let plan = ProviderPlan {
        lane: LaneInputs {
            pi_config: Tree {
                root: "/fixture".into(),
                manifest: artifact.clone(),
            },
        },
        task: artifact.clone(),
        catalog: artifact.clone(),
        stream_adapter: artifact,
        hosted: HostedRoutes {
            routes: vec![HostedRoute {
                id: "primary".into(),
                payer: PAYER.into(),
                endpoint: ENDPOINT.into(),
            }],
            max_attempts_per_request: 1,
        },
        provider: "openai-codex".into(),
        model: "gpt-6-luna".into(),
        max_requests: 12,
        budget_microusd: 700_000,
        max_context_bytes: 45_000,
        failover: None,
        classification_table_sha256: None,
        allow_shell: true,
        allow_background: false,
    };
    let spec = json!({"schema":SCHEMA,"proposal_sha256":PROPOSAL,"provider":"openai-codex","model":MODEL,
        "route_table_sha256":ROUTES,"catalog_sha256":CATALOG,"max_requests":12,
        "budget_microusd":700_000,"address":"93.184.216.34:443","tls_server_name":"chatgpt.com",
        "tls_root_sha256":crate::digest(CA), "descriptor":DESCRIPTOR_PATH,"descriptor_sha256":DESCRIPTOR_SHA});
    (spec, plan)
}

fn check(spec: &Value, plan: &ProviderPlan) -> io::Result<Binding> {
    let raw = serde_json::to_vec(spec).unwrap();
    Binding::check(
        DeploymentScope::Legacy,
        &raw,
        &crate::digest(&raw),
        plan,
        &Path::new(BASE).join("fixture-attempt"),
    )
}

#[test]
fn proposal_is_reproduced_without_address_lookup_or_source_access() {
    let (spec, plan) = inputs();
    assert_eq!(plan.hosted.digest(), ROUTES);
    assert_eq!(DESCRIPTOR_BYTES.len(), 186);
    assert_eq!(
        crate::digest(DESCRIPTOR_BYTES),
        "8fc791447cdf6dba36133374a6f6c41821a328fecf7598228b3ff90d5c2788d3"
    );
    check(&spec, &plan)
        .unwrap()
        .check_descriptor_bytes(DESCRIPTOR_BYTES)
        .unwrap();
    assert!(
        Binding::check(
            DeploymentScope::Legacy,
            &serde_json::to_vec(&spec).unwrap(),
            ROUTES,
            &plan,
            Path::new(BASE)
        )
        .is_err()
    );
}

#[test]
fn a11h_rebinds_descriptor_both_ways_without_changing_subscription() {
    let (legacy, plan) = inputs();
    let mut scoped = legacy.clone();
    scoped["descriptor"] = json!(A11H_DESCRIPTOR_PATH);
    scoped["descriptor_sha256"] = json!(A11H_DESCRIPTOR_SHA);
    let actual = br#"{"payers":{"chatgpt-subscription":{"kind":"chatgpt-pi-auth","path":"/var/lib/work-engine/a11h/a11-chatgpt-codex-owner/auth.json"}},"schema":"work-engine.pi-hosted-credentials.v1"}"#;
    let read = |spec: &Value| {
        let bytes = serde_json::to_vec(spec).unwrap();
        Binding::check(DeploymentScope::A11h, &bytes, &crate::digest(&bytes), &plan,
            &Path::new(DeploymentScope::A11h.base()).join("fixture-attempt"))
    };
    let attached = read(&scoped).unwrap();
    attached.check_descriptor_bytes(actual).unwrap();
    assert!(attached.check_descriptor_bytes(DESCRIPTOR_BYTES).is_err());
    assert!(read(&legacy).is_err());
    assert!(check(&scoped, &plan).is_err());
    scoped["descriptor_sha256"] = json!(DESCRIPTOR_SHA);
    assert!(read(&scoped).is_err());
}

#[test]
fn refuses_crossed_route_catalog_budgets_tls_scope_and_protected_reference() {
    let (spec, plan) = inputs();
    for (key, wrong) in [
        ("proposal_sha256", json!(CATALOG)),
        ("model", json!("other")),
        ("provider", json!("openai")),
        ("route_table_sha256", json!(CATALOG)),
        ("catalog_sha256", json!(ROUTES)),
        ("max_requests", json!(13)),
        ("budget_microusd", json!(700_001)),
        ("tls_server_name", json!("different.example")),
        ("address", json!("93.184.216.34:8443")),
        ("address", json!("chatgpt.com:443")),
        ("address", json!("127.0.0.1:443")),
        ("address", json!("10.0.0.1:443")),
        ("address", json!("[::ffff:127.0.0.1]:443")),
        ("descriptor", json!("")),
        ("descriptor", json!("/tmp/hosted-credentials.json")),
        (
            "descriptor",
            json!(Path::new(BASE).join("fixture-attempt/hosted-credentials.json")),
        ),
        (
            "descriptor",
            json!(Path::new(BASE).join("../crossed/hosted-credentials.json")),
        ),
    ] {
        let mut changed = spec.clone();
        changed[key] = wrong;
        assert!(
            check(&changed, &plan).is_err(),
            "accepted changed {key}: {:?}",
            changed[key]
        );
    }
    let mut with_fallback = plan.clone();
    with_fallback.hosted.routes.push(HostedRoute {
        id: "fallback".into(),
        payer: "api-credits".into(),
        endpoint: "https:openai-responses".into(),
    });
    let mut changed = spec.clone();
    changed["route_table_sha256"] = json!(with_fallback.hosted.digest());
    assert!(check(&changed, &with_fallback).is_err());
    let mut retrying = plan.clone();
    retrying.hosted.max_attempts_per_request = 2;
    changed["route_table_sha256"] = json!(retrying.hosted.digest());
    assert!(check(&changed, &retrying).is_err());
    let mut repinned = plan;
    repinned.model = "unapproved-model".into();
    changed = spec;
    changed["model"] = json!(repinned.model);
    assert!(check(&changed, &repinned).is_err());
}

#[test]
fn even_re_pinned_descriptors_refuse_extra_payer_env_secret_path_and_duplicate() {
    let (spec, plan) = inputs();
    let descriptor = std::str::from_utf8(DESCRIPTOR_BYTES).unwrap();
    let same_digest_required = check(&spec, &plan).unwrap();
    assert!(
        same_digest_required
            .check_descriptor_bytes(format!("{descriptor}\n").as_bytes())
            .is_err()
    );
    for wrong in [
        descriptor.replace("chatgpt-pi-auth", "api-key-env"),
        descriptor.replace("/auth.json", "/alternate.json"),
        descriptor.replace("\"payers\":{", "\"payers\":{\"fallback\":{},"),
        descriptor.replace("\"kind\":", "\"kind\":\"chatgpt-pi-auth\",\"kind\":"),
        descriptor.replace("\"kind\":", "\"secret\":\"unexpected\",\"kind\":"),
    ] {
        let mut changed = spec.clone();
        changed["descriptor_sha256"] = json!(crate::digest(wrong.as_bytes()));
        assert!(check(&changed, &plan).is_err());
        assert!(same_digest_required.check_descriptor_bytes(wrong.as_bytes()).is_err());
    }
}

#[test]
fn tls_attachment_accepts_only_the_selected_der_without_opening_access() {
    let (mut spec, plan) = inputs();
    let binding = check(&spec, &plan).unwrap();
    assert_eq!(binding.check_tls_root(CA.to_vec()).unwrap().len(), 1);
    let garbage = b"not DER".to_vec();
    assert!(binding.check_tls_root(garbage.clone()).is_err());
    spec["tls_root_sha256"] = json!(crate::digest(&garbage));
    assert!(check(&spec, &plan).unwrap().check_tls_root(garbage).is_err());
}
