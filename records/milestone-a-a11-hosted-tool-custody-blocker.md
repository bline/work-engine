# A11 governed Builder: tool custody blocker (offline)

The exact compact task selected by the operator is SHA-256
`90303c97192b9827a4be3942653f3aac5fce173d3d3963728bf2d50219e92de6`.
The real `Frame` serializer, including newline and the widest supported
consumption deadline, emits 2,137 bytes with workspace tools enabled (2,138
with them disabled) against the unchanged 4,096-byte atomic bound. This was
checked on the approved offline artifact, not the protected runtime source.
It does not grant dispatch. The original A11 objective and acceptance order
remain unchanged.

## The existing tool actuator cannot close the selected custody cut

1. `work-engine-manual-host/src/direct_runc/hosted/staging.rs` places the
   volatile Host state, including the prospective `coding-workspace`, on a
   bounded, non-propagating tmpfs in the attempt keeper's private mount view.
   `direct_runc/prepare/host.rs` does not move the stock Docker daemon into
   that scope. This is intentional: neither the attempt storage nor ownership
   of a host-global daemon is inherited by the direct launch.
2. `pi_coding.rs::{expected_mounts,coding_create_tool}` passes
   `state_dir/coding-workspace` as an ordinary Docker bind-source pathname.
   `pi_docker.rs::docker_command` clears ambient configuration and does not
   pass a bound workspace descriptor or attach to an attempt-owned daemon.
   The server-side pathname lookup in the ordinary daemon's view cannot
   acquire the backing created only in the private keeper view. An identically
   named path would not be evidence of the same backing.
3. Making the path visible would fix only lookup. `coding_collect_tool`
   observes Docker's inspect/stop/wait/remove/name-list outcomes. This is not
   independent evidence of the daemon-side writer's exact mount and cgroup,
   exclusion of surviving writers or disposal of task-derived command data.
   `direct_runc/containment.rs::Frontier` observes the exact receiver leaf;
   emptiness of that leaf does not cover Docker tool writers. Neither a shared
   host mount nor a procfs alias fixes the missing containment and cleanup
   authority. Gate A cannot freeze/consume this workspace as a settled source.

This falsifies using the existing actuator unchanged under the selected
custody boundary. It does not prove that no tool realization is possible.
The smallest proposed route is to keep `workspace_exec` on the existing FD3
protocol and select a separate, attempt-owned workspace-tool scope inside the
keeper's mount view. Its runtime and cleanup owner must bind the actual backing,
all descendants and the last writer exit before handing the frozen source to
Gate A. A previously approved equivalent scope could replace that choice if it
has those same effective properties. This is a tool-scope selection, not an
FD0 redecision, live approval, or relaxation of D7. Do not promote the old
inert retirement or the Docker name-list readback to an all-writer proof.

## Disposition

The hosted launch remains refused before Campaign spend or task-source access.
The direct retirement reader refuses export without governed all-writer
settlement. Native review's exact-export and dual-revocation code compiles on
the Server's `direct-a11-review` feature, but there is no governed export or
review permit. The Gate B reader requires an independently selected exact link
integrity decision and keeper terminal capture; the evaluator source patch is
not a keeper run or a link-integrity decision for an actual export. No D7,
Gate A, Gate B, export, review, live runtime, task release, or requalification
credit follows from these development checks. Retained evidence #7085 and the
private worktree's staged baseline `bc335af6bd129c760f880987538530a1e15043c5`
are unchanged.
