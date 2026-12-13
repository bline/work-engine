//! A11's approved logical subscription binding and separate installed attachment.
//! Cold selection opens only bounded nonsecret files. Access can be loaded only
//! by the dispatch adapter inside its live Campaign Create cut; inference still
//! requires the distinct one-use relay effect fence.
use super::super::invalid;
use super::super::resources::{fd_path, is_sha, open, protected, read_limit, read_private};
use crate::pi_docker::coding::{https::{CREDENTIALS_SCHEMA, HttpsTransport}, provider::ProviderPlan};
use serde::Deserialize;
use serde_json::{Value, json};
use slice_campaign::controlled_builder_admission::direct_runc::DeploymentScope;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

const NAME: &str = "hosted-provider-binding.json";
const SCHEMA: &str = "work-engine.direct-runc-codex-binding.v2";
const PROPOSAL: &str = "eec8a9cd16285a37f538d9bb875ebdf0a487208507d94602aac59d9e0ce66bcd";
const ENDPOINT: &str = "https:chatgpt-codex";
const PAYER: &str = "chatgpt-subscription";
const MODEL: &str = "gpt-6-luna";
const ROUTES: &str = "c628c2d698a73a887a9c557a13d2eb5d1fd8f5df2a5f99d5b6632fcf9e07a69b";
const CATALOG: &str = "dd30453068f310317abf35d9adc6d841339a1351f0c6925a6aff45d975e0257c";
const DESCRIPTOR: &str = "hosted-credentials.json";
const DESCRIPTOR_PATH: &str = "/var/lib/work-engine/direct-runc/a11-chatgpt-codex-owner/hosted-credentials.json";
const DESCRIPTOR_SHA: &str = "8fc791447cdf6dba36133374a6f6c41821a328fecf7598228b3ff90d5c2788d3";
const A11H_DESCRIPTOR_PATH: &str = "/var/lib/work-engine/a11h/a11-chatgpt-codex-owner/hosted-credentials.json";
const A11H_DESCRIPTOR_SHA: &str = "557757855272650d1df7f80aca2d77061d41aa6cc64ef7ecdcd2f8325b152b59";
const SOURCE: &str = "auth.json";
const TLS_ROOT: &str = "hosted-provider-tls-root.der";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    schema: String,
    proposal_sha256: String,
    provider: String,
    model: String,
    route_table_sha256: String,
    catalog_sha256: String,
    max_requests: u32,
    budget_microusd: u64,
    address: SocketAddrV4,
    tls_server_name: String,
    tls_root_sha256: String,
    descriptor: PathBuf,
    descriptor_sha256: String,
}

pub(super) struct Attachment {
    binding: Binding,
    tls: rustls::RootCertStore,
    selection_sha256: String,
}

impl Attachment {
    pub(super) fn load(scope: DeploymentScope, allocation: &Path, expected: &str, plan: &ProviderPlan) -> io::Result<Self> {
        let dir = protected(allocation, 0o700)?;
        let base = fd_path(&dir);
        let bytes = read_private(&base.join(NAME), 8192)?;
        let binding = Binding::check(scope, &bytes, expected, plan, allocation)?;
        binding.check_descriptor()?;
        let der = read_private(&base.join(TLS_ROOT), 16 * 1024)?;
        let tls = binding.check_tls_root(der)?;
        Ok(Self { binding, tls, selection_sha256: expected.into() })
    }

    pub(super) fn owner_directory(&self) -> &Path {
        self.binding.owner_directory()
    }

    // Consumed inside the fixed Create callback. No transport constructor
    // connects, consults ambient access/DNS, or opens any other payer source.
    pub(super) fn transport(self) -> io::Result<HttpsTransport> {
        let owner = self.binding.checked_owner()?;
        let access = private_member(&owner, SOURCE, 1024 * 1024)?;
        HttpsTransport::selected_a11_codex(
            &access,
            self.binding.address.into(),
            self.tls,
            json!({"transport":"one-init-https", "proposal_sha256":PROPOSAL,
                "binding_sha256":self.selection_sha256, "tls_root_sha256":self.binding.tls_root_sha256,
                "credentials_file_sha256":self.binding.descriptor_sha256,"payer_sources":{(PAYER):"chatgpt-pi-auth"}}),
        )
        .map_err(|_| invalid("selected subscription access or TLS configuration unavailable"))
    }
}

impl Binding {

    fn check(
        scope: DeploymentScope,
        bytes: &[u8],
        expected: &str,
        plan: &ProviderPlan,
        allocation: &Path,
    ) -> io::Result<Self> {
        let bad = || invalid("selected one-init Codex binding is absent, crossed or unsupported");
        if crate::digest(bytes) != expected {
            return Err(bad());
        }
        let selected: Self = serde_json::from_value(strict(bytes)?).map_err(|_| bad())?;
        let [route] = plan.hosted.routes.as_slice() else {
            return Err(bad());
        };
        plan.hosted.validate().map_err(|_| bad())?;
        let parent = selected.descriptor.parent().ok_or_else(bad)?;
        let relative = selected.descriptor.strip_prefix(scope.base()).map_err(|_| bad())?;
        let (descriptor, descriptor_sha256) = match scope {
            DeploymentScope::Legacy => (DESCRIPTOR_PATH, DESCRIPTOR_SHA),
            DeploymentScope::A11h => (A11H_DESCRIPTOR_PATH, A11H_DESCRIPTOR_SHA),
        };
        if selected.schema != SCHEMA
            || selected.proposal_sha256 != PROPOSAL
            || selected.provider != "openai-codex"
            || selected.provider != plan.provider
            || selected.model != MODEL
            || selected.model != plan.model
            || selected.route_table_sha256 != ROUTES
            || selected.route_table_sha256 != plan.hosted.digest()
            || selected.catalog_sha256 != CATALOG
            || selected.catalog_sha256 != plan.catalog.sha256
            || plan.hosted.max_attempts_per_request != 1
            || route.id != "primary"
            || route.payer != PAYER
            || route.endpoint != ENDPOINT
            || plan.failover.is_some()
            || plan.classification_table_sha256.is_some()
            || selected.max_requests != super::MAX_PROVIDER_REQUESTS
            || selected.max_requests != plan.max_requests
            || selected.budget_microusd != 700_000
            || selected.budget_microusd != plan.budget_microusd
            || selected.address.port() != 443
            || !address_scope(*selected.address.ip())
            || selected.tls_server_name != "chatgpt.com"
            || !matches!(relative.components().collect::<Vec<_>>().as_slice(),
                [Component::Normal(_), Component::Normal(name)] if *name == DESCRIPTOR)
            || overlaps(parent, allocation)
            || !is_sha(&selected.tls_root_sha256)
            || selected.descriptor.as_os_str() != descriptor
            || selected.descriptor_sha256 != descriptor_sha256
        {
            return Err(bad());
        }
        Ok(selected)
    }

    fn owner_directory(&self) -> &Path {
        self.descriptor.parent().expect("validated descriptor path")
    }

    fn checked_owner(&self) -> io::Result<std::fs::File> {
        let owner = protected(self.owner_directory(), 0o700)?;
        if owner.metadata()?.gid() != 0 {
            return Err(invalid("provider directory lacks root group custody"));
        }
        Ok(owner)
    }

    fn check_descriptor(&self) -> io::Result<()> {
        self.check_descriptor_bytes(&private_member(&self.checked_owner()?, DESCRIPTOR, 4096)?)
    }

    fn check_tls_root(&self, der: Vec<u8>) -> io::Result<rustls::RootCertStore> {
        if crate::digest(&der) != self.tls_root_sha256 {
            return Err(invalid("provider TLS root differs from selection"));
        }
        let mut roots = rustls::RootCertStore::empty();
        roots.add(der.into()).map_err(|_| invalid("invalid selected TLS root"))?;
        Ok(roots)
    }

    fn check_descriptor_bytes(&self, raw: &[u8]) -> io::Result<()> {
        if crate::digest(raw) != self.descriptor_sha256
            || strict(raw)?
                != json!({"schema":CREDENTIALS_SCHEMA,"payers":{(PAYER):{
                    "kind":"chatgpt-pi-auth","path": self.owner_directory().join(SOURCE)
                }}})
        {
            return Err(invalid(
                "provider descriptor crosses selected payer, source or bytes",
            ));
        }
        Ok(())
    }
}

fn private_member(owner: &std::fs::File, name: &str, limit: u64) -> io::Result<Vec<u8>> {
    let file = open(&fd_path(owner).join(name), false)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || (meta.uid(), meta.gid(), meta.mode() & 0o7777) != (0, 0, 0o600)
        || meta.nlink() != 1
        || meta.dev() != owner.metadata()?.dev()
        || !(1..=limit).contains(&meta.len())
    {
        return Err(invalid("provider owner member is not a bounded private root file"));
    }
    let raw = read_limit(file, limit)?;
    if raw.len() as u64 != meta.len() {
        return Err(invalid("provider owner member changed while reading"));
    }
    Ok(raw)
}

fn strict(raw: &[u8]) -> io::Result<Value> {
    lifecycle_wire::parse_strict_json(raw).map_err(|_| invalid("invalid provider binding JSON"))
}

pub(super) fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

// This checks only address shape/scope. The address's provenance, upstream
// name, TLS trust selection and effect authority must be established elsewhere.
fn address_scope(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 168, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

#[cfg(test)]
mod tests;
