//! Custody of the hosted attempt's distinct, read-only workspace-tool root.
//! This record joins the prepared mount to the administrative selection; it
//! confers neither tool dispatch nor disposal authority.
use super::{
    BackingPin, DirectoryIdentity, InputIdentity, ResourcePins, check_loop_inactive_identity,
    check_prepared_loop, hash, immutable_image, invalid, open, open_prepared_loop, prepared_mount,
    protected, read_limit, release_prepared_mount, root_file, verify_root_backing,
};
use crate::direct_runc::oci::workspace_tool::SLOT;
use serde::{Deserialize, Serialize};
use slice_campaign::controlled_builder_admission::direct_runc::{DeploymentScope, PreparedLoop};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};

pub(in crate::direct_runc) const BACKING: &str = "tool.squashfs";
pub(in crate::direct_runc) const INPUT_IMAGE: &str = "workspace-tool.squashfs";
pub(in crate::direct_runc) const INPUT_INVENTORY: &str = "workspace-tool-startup-inventory.json";
pub(in crate::direct_runc) const INPUT_PROVENANCE: &str = "workspace-tool-image.json";
pub(in crate::direct_runc) const IMAGE_LEN: u64 = 722_800_640;
pub(in crate::direct_runc) const IMAGE_SHA256: &str =
    "64a4404f1b5133ca4aabcdd9524b039d36a2d09306cee2f0bcec30835c13baf0";
pub(in crate::direct_runc) const INVENTORY_LEN: u64 = 14_080_595;
pub(in crate::direct_runc) const INVENTORY_SHA256: &str =
    "e4bd89ba779502edb90edd3bd63e104af6a132bfd4b74adc8d0c5a8fd96eb32e";
pub(in crate::direct_runc) const PROVENANCE_SHA256: &str =
    "8ee34c9aa3db5b66c6fa1cd4617cf05541c1ff3f1bde87677617f105323401d7";
const ENTRY: &[u8] = include_bytes!("../../../receiver/workspace-tool-entry.sh");

pub(in crate::direct_runc) fn target(allocation: &Path) -> PathBuf {
    allocation.join(SLOT).join("b/rootfs")
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::direct_runc) struct ToolRoot {
    pub(super) image_sha256: String,
    pub(super) inventory_sha256: String,
    pub(super) provenance_sha256: String,
    pub(in crate::direct_runc) backing: InputIdentity,
    pub(in crate::direct_runc) loop_number: u32,
    pub(in crate::direct_runc) loop_rdev: u64,
    pub(in crate::direct_runc) root: DirectoryIdentity,
    pub(in crate::direct_runc) unmounted_root: DirectoryIdentity,
}

fn physical(dir: &DirectoryIdentity) -> (u64, u64) {
    (dir.device, dir.inode)
}

impl ToolRoot {
    pub(in crate::direct_runc) fn measured(
        backing: InputIdentity,
        loop_number: u32,
        loop_rdev: u64,
        root: DirectoryIdentity,
        unmounted_root: DirectoryIdentity,
    ) -> Self {
        Self {
            image_sha256: IMAGE_SHA256.into(),
            inventory_sha256: INVENTORY_SHA256.into(),
            provenance_sha256: PROVENANCE_SHA256.into(),
            backing,
            loop_number,
            loop_rdev,
            root,
            unmounted_root,
        }
    }

    pub(in crate::direct_runc) fn check_selection(
        &self,
        scope: DeploymentScope,
        receiver: &ResourcePins,
    ) -> io::Result<()> {
        if let Some((number, _)) = scope.exact_prepared_loop(PreparedLoop::Receiver) {
            check_prepared_loop(scope, PreparedLoop::Receiver, number, receiver.root.device)?;
        }
        check_prepared_loop(scope, PreparedLoop::WorkspaceTool, self.loop_number, self.loop_rdev)?;
        if self.image_sha256 != IMAGE_SHA256
            || self.inventory_sha256 != INVENTORY_SHA256
            || self.provenance_sha256 != PROVENANCE_SHA256
            || self.root.device != self.loop_rdev
            || self.loop_rdev == 0
            || self.root.device == receiver.root.device
            || self.backing.inode == 0
            || self.root.inode == 0
            || self.root.mount_id == 0
            || self.unmounted_root.inode == 0
            || self.unmounted_root.mount_id == 0
            || [&self.unmounted_root, &receiver.root, &receiver.output]
                .iter()
                .any(|other| {
                    physical(other) == physical(&self.root) || other.mount_id == self.root.mount_id
                })
        {
            return Err(invalid(
                "workspace-tool root is not the distinct pinned preparation",
            ));
        }
        Ok(())
    }

    pub(in crate::direct_runc) fn check_keeper_view(
        &self, scope: DeploymentScope, allocation: &Path,
    ) -> io::Result<()> {
        self.open_keeper_view(scope, allocation).map(drop)
    }

    pub(in crate::direct_runc) fn open_keeper_view(
        &self, scope: DeploymentScope, allocation: &Path,
    ) -> io::Result<File> {
        let mount = target(allocation);
        protected(&allocation.join(SLOT), 0o700)?;
        protected(&allocation.join(SLOT).join("b"), 0o700)?;
        let root = open(&mount, true)?;
        let backing = open(&allocation.join(BACKING), false)?;
        let loop_dev = open_prepared_loop(
            scope, PreparedLoop::WorkspaceTool, self.loop_number, self.loop_rdev,
        )?;
        let pin = BackingPin {
            root: self.root.clone(),
            backing: self.backing,
            length: IMAGE_LEN,
            loop_number: self.loop_number,
            loop_rdev: self.loop_rdev,
        };
        if DirectoryIdentity::observe(&root)? != self.root {
            return Err(invalid("workspace-tool root mount identity changed"));
        }
        verify_root_backing(&root, &backing, &loop_dev, &pin)?;
        let rows = read_limit(File::open("/proc/self/mountinfo")?, 1024 * 1024)?;
        prepared_mount(
            std::str::from_utf8(&rows).map_err(invalid)?,
            mount
                .to_str()
                .ok_or_else(|| invalid("invalid tool mount path"))?,
            self.root.mount_id,
        )?;
        if hash(
            &root_file(&root, "workspace-tool-entry.sh")?,
            ENTRY.len() as u64,
        )? != crate::digest(ENTRY)
        {
            return Err(invalid(
                "workspace-tool entry differs from the exact packed source",
            ));
        }
        Ok(root)
    }

    pub(in crate::direct_runc) fn check_admin_views(
        &self,
        allocation: &Path,
        keeper: u32,
    ) -> io::Result<()> {
        let mount = target(allocation);
        let outside = DirectoryIdentity::observe(&protected(&mount, 0o700)?)?;
        let inside = DirectoryIdentity::observe(&open(
            &PathBuf::from(format!("/proc/{keeper}/root"))
                .join(mount.strip_prefix("/").map_err(invalid)?),
            true,
        )?)?;
        let backing = open(&allocation.join(BACKING), false)?;
        immutable_image(&backing, self.backing, IMAGE_LEN)?;
        if physical(&outside) != physical(&self.unmounted_root) || inside != self.root {
            return Err(invalid(
                "workspace-tool mount not isolated to the selected keeper view",
            ));
        }
        Ok(())
    }

    /// Requires the caller's separate cleanup grant and proof of no mounted
    /// users of this root; not a callable dispatch or cleanup decision.
    pub(in crate::direct_runc) fn finish_mount_release(
        &self, scope: DeploymentScope, allocation: &Path,
    ) -> io::Result<()> {
        self.check_keeper_view(scope, allocation)?;
        let uncovered = release_prepared_mount(&target(allocation), self.root.mount_id)?;
        if uncovered != self.unmounted_root {
            return Err(invalid("workspace-tool underlying directory changed"));
        }
        self.check_released(scope, allocation)
    }

    pub(in crate::direct_runc) fn check_released(
        &self, scope: DeploymentScope, allocation: &Path,
    ) -> io::Result<()> {
        if DirectoryIdentity::observe(&open(&target(allocation), true)?)? != self.unmounted_root {
            return Err(invalid("workspace-tool root is still mounted or crossed"));
        }
        check_loop_inactive_identity(
            scope, PreparedLoop::WorkspaceTool, self.loop_number, self.loop_rdev,
        )
    }
}

#[cfg(test)]
#[test]
fn workspace_tool_root_rejects_crossed_pins_and_receiver_mount() {
    let (_, receiver, _) = crate::direct_runc::oci::tests::test_plan();
    let id = |device, inode, mount_id| DirectoryIdentity {
        device,
        inode,
        mount_id,
    };
    let exact = ToolRoot::measured(
        InputIdentity {
            device: 12,
            inode: 33,
        },
        7,
        1799,
        id(1799, 55, 345),
        id(12, 40, 344),
    );
    let scope = DeploymentScope::Legacy;
    exact.check_selection(scope, &receiver).unwrap();
    let mut wrong = exact.clone();
    wrong.inventory_sha256 = "f".repeat(64);
    assert!(wrong.check_selection(scope, &receiver).is_err());
    let mut wrong = exact.clone();
    wrong.root.mount_id = receiver.output.mount_id;
    assert!(wrong.check_selection(scope, &receiver).is_err());
    let mut wrong = exact.clone();
    wrong.unmounted_root = wrong.root.clone();
    assert!(wrong.check_selection(scope, &receiver).is_err());
    let mut wrong = exact;
    wrong.root = receiver.root.clone();
    wrong.loop_rdev = wrong.root.device;
    assert!(wrong.check_selection(scope, &receiver).is_err());
}

#[cfg(test)]
#[test]
fn exact_a11h_pair_rejects_swapped_wrong_number_and_wrong_mount_pins() {
    let (scope, legacy) = (DeploymentScope::A11h, DeploymentScope::Legacy);
    let (_, mut receiver, _) = crate::direct_runc::oci::tests::test_plan();
    let dir = |device, inode, mount_id| DirectoryIdentity { device, inode, mount_id };
    let id = InputIdentity { device: 12, inode: 33 };
    receiver.root.device = libc::makedev(7, 49);
    let tool = |number, rdev| ToolRoot::measured(id, number, rdev, dir(rdev, 55, 345), dir(12, 40, 344));
    let exact = tool(50, libc::makedev(7, 50));
    exact.check_selection(scope, &receiver).unwrap();

    let arbitrary = tool(3, libc::makedev(7, 3));
    assert!(arbitrary.check_selection(legacy, &receiver).is_ok());
    assert!(arbitrary.check_selection(scope, &receiver).is_err());
    assert!(tool(49, exact.loop_rdev).check_selection(scope, &receiver).is_err());
    assert!(tool(50, libc::makedev(8, 50)).check_selection(scope, &receiver).is_err());
    let mut crossed_mount = exact.clone();
    crossed_mount.root.device = libc::makedev(7, 51);
    assert!(crossed_mount.check_selection(scope, &receiver).is_err());
    receiver.root.device = libc::makedev(7, 50);
    assert!(tool(49, libc::makedev(7, 49)).check_selection(scope, &receiver).is_err());
    receiver.root.device = libc::makedev(8, 49);
    assert!(exact.check_selection(scope, &receiver).is_err());
}
