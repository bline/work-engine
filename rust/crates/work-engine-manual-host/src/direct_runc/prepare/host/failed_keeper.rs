//! Read-only reconciliation of the old failed keeper. The caller archives
//! the observations before evaluating a refusal or crossing an effect boundary.
use super::{boot_id, invalid, require_absent, service, service_cgroup, system_command};
use crate::direct_runc::stock_runtime::installed;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

const SHOW: &str = "--property=Id,LoadState,MainPID,ExecMainPID,InvocationID,ActiveState,SubState,Result,ControlGroup,ExecMainCode,ExecMainStatus,FragmentPath,DropInPaths,UnitFileState,ActiveEnterTimestampMonotonic,Transient,NRestarts,ExecStart,PrivateMounts,MountFlags,Job,Restart,NeedDaemonReload";
const MANAGER: &str = "org.freedesktop.systemd1";
const EXIT_MESSAGE_ID: &str = "98e322203f7a4ed290d09fe03c09fe15";
pub(in super::super) const BEFORE: &str = "failed-keeper-before.json";
pub(in super::super) const AT_EFFECT: &str = "failed-keeper-at-effect.json";
pub(in super::super) const HISTORY: &str = "failed-keeper-history.json";

#[derive(Serialize)]
pub(in super::super) struct Readback {
    status: Option<i32>,
    stdout: String,
    stderr: String,
    incomplete: Option<String>,
}

impl Readback {
    fn capture(command: io::Result<Command>) -> Self {
        const LIMIT: usize = 32768;
        match command.and_then(|mut cmd| cmd.output()) {
            Ok(output) => {
                let oversized = output.stdout.len() > LIMIT || output.stderr.len() > LIMIT;
                let (out, err) = (
                    &output.stdout[..output.stdout.len().min(LIMIT)],
                    &output.stderr[..output.stderr.len().min(LIMIT)],
                );
                Self {
                    status: output.status.code(),
                    stdout: String::from_utf8_lossy(out).into_owned(),
                    stderr: String::from_utf8_lossy(err).into_owned(),
                    incomplete: if oversized {
                        Some(format!(
                            "output exceeded bound: stdout {}, stderr {} bytes",
                            output.stdout.len(),
                            output.stderr.len()
                        ))
                    } else if std::str::from_utf8(out).is_err() || std::str::from_utf8(err).is_err()
                    {
                        Some("non-UTF-8 output (lossy diagnostic)".into())
                    } else {
                        None
                    },
                }
            }
            Err(error) => Self::unavailable(error.to_string()),
        }
    }

    fn unavailable(reason: String) -> Self {
        Self {
            status: None,
            stdout: String::new(),
            stderr: String::new(),
            incomplete: Some(reason),
        }
    }

    fn text(&self, label: &str) -> io::Result<&str> {
        if self.status != Some(0) || !self.stderr.is_empty() || self.incomplete.is_some() {
            return Err(invalid(format!(
                "{label} readback failed; see captured observation"
            )));
        }
        Ok(&self.stdout)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Bus<T> {
    #[serde(rename = "type")]
    signature: String,
    data: T,
}

fn typed<T: serde::de::DeserializeOwned>(raw: &str, signature: &str) -> io::Result<T> {
    let value: Bus<T> = serde_json::from_str(raw).map_err(invalid)?;
    if value.signature != signature {
        return Err(invalid(format!(
            "unexpected systemd D-Bus type; expected {signature}"
        )));
    }
    Ok(value.data)
}

fn bus(args: &[&str]) -> Readback {
    Readback::capture(system_command("/usr/bin/busctl").map(|mut cmd| {
        cmd.args(["--system", "--json=short", "--timeout=5s"])
            .args(args);
        cmd
    }))
}

fn object(raw: &str) -> io::Result<String> {
    let [path]: [String; 1] = typed(raw, "o")?;
    if !path
        .strip_prefix("/org/freedesktop/systemd1/unit/")
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
    {
        return Err(invalid("GetUnit did not identify a systemd unit object"));
    }
    Ok(path)
}

// The installed manager defines the wire tuple. Only the command identity
// prefix is governing. The typed timestamps, PID and exit tail are diagnostic.
type ExecStart = (String, Vec<String>, bool, u64, u64, u64, u64, u32, i32, i32);

fn command_identity(raw: &str, exe: &str, attempt: &str, intent: &str) -> io::Result<()> {
    let [(path, argv, ignore_failure, ..)]: [ExecStart; 1] = typed(raw, "a(sasbttttuii)")?;
    if path != exe || argv != [exe, "__prepare-custody", attempt, intent] || ignore_failure {
        return Err(invalid(
            "retained keeper ExecStart command identity crossed",
        ));
    }
    Ok(())
}

#[derive(Serialize)]
pub(in super::super) struct Current {
    show: Readback,
    get_unit: Readback,
    exec_start: Readback,
    bus_invocation: Readback,
    boot: Result<String, String>,
    fragment_sha256: Result<String, String>,
    cgroup_absent: Result<(), String>,
    failed_pid_absent: Result<(), String>,
}

pub(in super::super) struct Failed<'a> {
    pub attempt: &'a str,
    pub pid: u32,
    pub invocation: &'a str,
    pub launcher: &'a str,
    pub intent: &'a str,
    pub boot: &'a str,
    pub fragment_sha256: &'a str,
}

impl Failed<'_> {
    fn fragment(name: &str) -> PathBuf {
        Path::new("/run/systemd/transient").join(name)
    }

    pub fn current(&self) -> io::Result<Current> {
        let name = service(self.attempt)?;
        // GetUnit does not load a missing/replacement definition on our behalf.
        let get_unit = bus(&[
            "call",
            MANAGER,
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "GetUnit",
            "s",
            &name,
        ]);
        let (show, exec_start, bus_invocation) = match get_unit.text("GetUnit").and_then(object) {
            Ok(path) => (
                Readback::capture(system_command("/usr/bin/systemctl").map(|mut cmd| {
                    cmd.args(["--system", "show", "--all", SHOW, "--", &name]);
                    cmd
                })),
                bus(&[
                    "get-property",
                    MANAGER,
                    &path,
                    "org.freedesktop.systemd1.Service",
                    "ExecStart",
                ]),
                bus(&[
                    "get-property",
                    MANAGER,
                    &path,
                    "org.freedesktop.systemd1.Unit",
                    "InvocationID",
                ]),
            ),
            Err(error) => (
                Readback::unavailable(error.to_string()),
                Readback::unavailable(error.to_string()),
                Readback::unavailable(error.to_string()),
            ),
        };
        Ok(Current {
            show,
            get_unit,
            exec_start,
            bus_invocation,
            boot: boot_id().map_err(|e| e.to_string()),
            fragment_sha256: installed(&Self::fragment(&name))
                .and_then(|f| super::read_limit(f, 16 * 1024))
                .map(|b| crate::digest(&b))
                .map_err(|e| e.to_string()),
            cgroup_absent: service_cgroup(self.attempt)
                .and_then(|p| require_absent(&p))
                .map_err(|e| e.to_string()),
            // PID reuse is not authority to touch another process.
            failed_pid_absent: require_absent(&Path::new("/proc").join(self.pid.to_string()))
                .map_err(|e| e.to_string()),
        })
    }

    pub fn check_current(&self, current: &Current) -> io::Result<()> {
        let name = service(self.attempt)?;
        let mut fields = BTreeMap::new();
        for row in current.show.text("failed keeper properties")?.lines() {
            let (k, v) = row
                .split_once('=')
                .ok_or_else(|| invalid("malformed failed keeper property"))?;
            if fields.insert(k, v).is_some() {
                return Err(invalid(format!("duplicate failed keeper property {k}")));
            }
        }
        let fragment = Self::fragment(&name);
        let fragment = fragment
            .to_str()
            .ok_or_else(|| invalid("invalid keeper fragment path"))?;
        for (key, value) in [
            ("Id", name.as_str()),
            ("LoadState", "loaded"),
            ("Transient", "yes"),
            ("FragmentPath", fragment),
            ("DropInPaths", ""),
            ("InvocationID", self.invocation),
            ("MainPID", "0"),
            ("ActiveState", "failed"),
            ("SubState", "failed"),
            ("Result", "exit-code"),
            ("ControlGroup", ""),
            ("Job", ""),
            ("Restart", "no"),
        ] {
            if fields.get(key) != Some(&value) {
                return Err(invalid(format!("retained keeper property {key} crossed")));
            }
        }
        if current.boot.as_deref() != Ok(self.boot)
            || current.fragment_sha256.as_deref() != Ok(self.fragment_sha256)
        {
            return Err(invalid(
                "retained keeper boot or exact transient definition crossed",
            ));
        }
        object(current.get_unit.text("GetUnit")?)?;
        let id: [u8; 16] = typed(current.bus_invocation.text("typed invocation")?, "ay")?;
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        if hex != self.invocation {
            return Err(invalid("typed keeper invocation crossed"));
        }
        command_identity(
            current.exec_start.text("typed ExecStart")?,
            self.launcher,
            self.attempt,
            self.intent,
        )?;
        if current.cgroup_absent.is_err() || current.failed_pid_absent.is_err() {
            return Err(invalid(
                "original keeper PID or canonical cgroup absence not established",
            ));
        }
        Ok(())
    }

    pub fn history(&self) -> io::Result<Readback> {
        let name = service(self.attempt)?;
        Ok(Readback::capture(system_command("/usr/bin/journalctl").map(|mut cmd| {
            cmd.args(["--boot", "--no-pager", "--lines=20", "--output=json",
                "--output-fields=MESSAGE,MESSAGE_ID,_BOOT_ID,_PID,_UID,_SYSTEMD_UNIT,_SYSTEMD_INVOCATION_ID,UNIT,INVOCATION_ID,EXIT_CODE,EXIT_STATUS"])
                .arg(format!("_SYSTEMD_UNIT={name}")).arg(format!("_SYSTEMD_INVOCATION_ID={}", self.invocation))
                .args(["+", "_PID=1", "_UID=0"])
                .arg(format!("UNIT={name}")).arg(format!("INVOCATION_ID={}", self.invocation))
                .arg(format!("MESSAGE_ID={EXIT_MESSAGE_ID}"));
            cmd
        })))
    }

    pub fn check_history(&self, history: &Readback) -> io::Result<()> {
        let name = service(self.attempt)?;
        let boot = self.boot.replace('-', "");
        let pid = self.pid.to_string();
        let mut refusal = 0;
        let mut exit = 0;
        for line in history.text("failed keeper journal")?.lines() {
            let row: Value = serde_json::from_str(line).map_err(invalid)?;
            let has = |pairs: &[(&str, &str)]| {
                pairs
                    .iter()
                    .all(|(k, v)| row.get(k).and_then(Value::as_str) == Some(v))
            };
            if !has(&[("_BOOT_ID", &boot), ("_UID", "0")]) {
                continue;
            }
            if has(&[
                ("_SYSTEMD_UNIT", &name),
                ("_SYSTEMD_INVOCATION_ID", self.invocation),
                ("_PID", &pid),
                (
                    "MESSAGE",
                    "direct runc experiment: keeper mount parent is shared or ambiguous",
                ),
            ]) {
                refusal += 1;
            }
            if has(&[
                ("_PID", "1"),
                ("UNIT", &name),
                ("INVOCATION_ID", self.invocation),
                ("MESSAGE_ID", EXIT_MESSAGE_ID),
                ("EXIT_CODE", "exited"),
                ("EXIT_STATUS", "1"),
            ]) {
                exit += 1;
            }
        }
        if refusal != 1 || exit != 1 {
            return Err(invalid(
                "exact keeper refusal or PID 1 exit witness not joined to the original invocation",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RETAINED: Failed<'static> = Failed {
        attempt: "9864d6557a95de4df9aa8598b2a6141b95f5a0361fe1f02bd6b992dc1c0082a4",
        pid: 1836300,
        invocation: "e74f4148519d4c96a6703da4c55a7acd",
        launcher: "/var/lib/work-engine/direct-runc-prep-a18fc7ff/work-engine-direct-runc-experiment",
        intent: "55673d63913978aeeba45f38d7a9b0783a1d1ae1eae8123b9e2b7bea7b6a15d6",
        boot: "f72ebec9-0ae2-4c46-96d8-edaa40bdda0a",
        fragment_sha256: "e13a1aa98ab4e292917dffac70c0d9f02e7862117be06866ecffff6a51287d92",
    };

    fn readback(stdout: String) -> Readback {
        Readback {
            status: Some(0),
            stdout,
            stderr: String::new(),
            incomplete: None,
        }
    }

    fn sample(populated: bool) -> Current {
        let f = RETAINED;
        let name = service(f.attempt).unwrap();
        let exe = f.launcher;
        // The historical populated suffix was seen in systemctl rendering.
        // Its D-Bus timestamps are modeled, not a captured old D-Bus payload.
        let (main, code, status, start, stop, pid, code_name, status_name) = if populated {
            (f.pid, 1, 1, 1, 2, f.pid, "exited", "1")
        } else {
            (0, 0, 0, 0, 0, 0, "(null)", "0/0")
        };
        let mut systemctl = format!(
            "Id={name}\nLoadState=loaded\nTransient=yes\nFragmentPath=/run/systemd/transient/{name}\nDropInPaths=\nInvocationID={}\nMainPID=0\nActiveState=failed\nSubState=failed\nResult=exit-code\nControlGroup=\nJob=\nRestart=no\n",
            f.invocation
        );
        systemctl += &format!(
            "UnitFileState=transient\nNRestarts=0\nActiveEnterTimestampMonotonic=0\nPrivateMounts=yes\nMountFlags=\nExecMainPID={main}\nExecMainCode={code}\nExecMainStatus={status}\nExecStart={{ path={exe} ; argv[]={exe} __prepare-custody {} {} ; ignore_errors=no ; start_time=[{}] ; stop_time=[{}] ; pid={pid} ; code={code_name} ; status={status_name} }}\n",
            f.attempt,
            f.intent,
            if populated { "earlier" } else { "n/a" },
            if populated { "later" } else { "n/a" }
        );
        Current {
            show: readback(systemctl),
            get_unit: readback(json!({"type":"o", "data":["/org/freedesktop/systemd1/unit/keeper_2eservice"]}).to_string()),
            exec_start: readback(json!({"type":"a(sasbttttuii)", "data":[[exe, [exe, "__prepare-custody", f.attempt, f.intent], false, start, start, stop, stop, pid, code, status]]}).to_string()),
            bus_invocation: readback(json!({"type":"ay", "data":[231,79,65,72,81,157,76,150,166,112,61,164,197,90,122,205]}).to_string()),
            boot: Ok(f.boot.into()), fragment_sha256: Ok(f.fragment_sha256.into()),
            failed_pid_absent: Ok(()), cgroup_absent: Ok(()),
        }
    }

    #[test]
    fn retained_keeper_accepts_populated_and_cleared_command_history() {
        // Both snapshots pass the same check across the actual effect boundary.
        for populated in [true, false] {
            RETAINED.check_current(&sample(populated)).unwrap();
        }
        let mut actual_shape = sample(false);
        actual_shape.show.stdout = actual_shape.show.stdout.replace(
            "ExecMainPID=0\nExecMainCode=0\nExecMainStatus=0",
            "ExecMainPID=1836300\nExecMainCode=1\nExecMainStatus=1",
        );
        RETAINED.check_current(&actual_shape).unwrap();
        actual_shape.show.stdout = actual_shape
            .show
            .stdout
            .lines()
            .filter(|line| {
                !line.starts_with("ExecMain") && !line.starts_with("ActiveEnterTimestampMonotonic=")
            })
            .collect::<Vec<_>>()
            .join("\n");
        RETAINED.check_current(&actual_shape).unwrap();
    }

    #[test]
    fn retained_keeper_refuses_command_and_tuple_substitutions() {
        let mutations: &[(&[usize], Value)] = &[
            (&[0, 0], json!("/usr/bin/false")),
            (&[0, 1, 0], json!("different-argv-zero")),
            (&[0, 1, 1], json!("__continue-prepare-custody")),
            (&[0, 1, 2], json!("different-attempt")),
            (&[0, 1, 3], json!("different-intent")),
            (&[0, 1], json!(["extra", "arguments"])),
            (&[0, 2], json!(true)),
            (&[0, 3], json!("not-a-timestamp")),
            (&[], json!([])),
        ];
        for (path, replacement) in mutations {
            let mut s = sample(false);
            let mut v: Value = serde_json::from_str(&s.exec_start.stdout).unwrap();
            let mut entry = &mut v["data"];
            for index in *path {
                entry = &mut entry[*index];
            }
            *entry = replacement.clone();
            s.exec_start.stdout = v.to_string();
            assert!(RETAINED.check_current(&s).is_err(), "{path:?}");
        }
        for change in ["duplicate", "wrong signature"] {
            let mut s = sample(false);
            let mut v: Value = serde_json::from_str(&s.exec_start.stdout).unwrap();
            if change == "duplicate" {
                let row = v["data"][0].clone();
                v["data"].as_array_mut().unwrap().push(row);
            } else {
                v["type"] = json!("as");
            }
            s.exec_start.stdout = v.to_string();
            assert!(RETAINED.check_current(&s).is_err(), "{change}");
        }
    }

    #[test]
    fn retained_keeper_refuses_current_generation_placement_and_definition_drift() {
        for (old, new) in [
            ("Id=we-direct-", "Id=alias-"),
            ("LoadState=loaded", "LoadState=not-found"),
            ("InvocationID=e74", "InvocationID=aaa"),
            ("MainPID=0", "MainPID=55"),
            ("ActiveState=failed", "ActiveState=active"),
            ("SubState=failed", "SubState=auto-restart"),
            ("ControlGroup=\n", "ControlGroup=/foreign.scope\n"),
            ("Job=\n", "Job=45\n"),
            ("Restart=no", "Restart=always"),
            ("FragmentPath=/run/", "FragmentPath=/etc/"),
            ("DropInPaths=\n", "DropInPaths=/foreign.conf\n"),
            ("Transient=yes", "Transient=no"),
            ("Result=exit-code", "Result=success"),
        ] {
            let mut s = sample(false);
            s.show.stdout = s.show.stdout.replacen(old, new, 1);
            assert!(RETAINED.check_current(&s).is_err(), "{new}");
        }
        let mut s = sample(false);
        s.bus_invocation.stdout = s.bus_invocation.stdout.replace("231", "230");
        assert!(RETAINED.check_current(&s).is_err());
        let mut s = sample(false);
        s.fragment_sha256 = Ok("different file bytes".into());
        assert!(RETAINED.check_current(&s).is_err());
        let mut s = sample(false);
        s.boot = Ok("different boot".into());
        assert!(RETAINED.check_current(&s).is_err());
        for (pid, group) in [(true, false), (false, true)] {
            let mut s = sample(false);
            if pid {
                s.failed_pid_absent = Err("present as a reused PID".into());
            }
            if group {
                s.cgroup_absent = Err("present as an empty cgroup".into());
            }
            assert!(RETAINED.check_current(&s).is_err());
        }
    }

    #[test]
    fn retained_keeper_joins_independent_refusal_and_pid1_exit_by_boot_and_invocation() {
        let f = RETAINED;
        let unit = service(f.attempt).unwrap();
        let boot = f.boot.replace('-', "");
        let pid = f.pid.to_string();
        let refusal = json!({"_BOOT_ID": boot, "_PID": pid, "_UID":"0", "_SYSTEMD_UNIT":unit,
            "_SYSTEMD_INVOCATION_ID":f.invocation, "MESSAGE":"direct runc experiment: keeper mount parent is shared or ambiguous"});
        let exit = json!({"_BOOT_ID":boot, "_PID":"1", "_UID":"0", "UNIT":unit, "INVOCATION_ID":f.invocation,
            "MESSAGE_ID":EXIT_MESSAGE_ID, "EXIT_CODE":"exited", "EXIT_STATUS":"1"});
        let joined = |r: &Value, e: &Value| readback(format!("{r}\n{e}\n"));
        f.check_history(&joined(&refusal, &exit)).unwrap();
        for (k, v) in [
            ("_PID", "2"),
            ("_UID", "1000"),
            ("INVOCATION_ID", "different"),
            ("_BOOT_ID", "different"),
            ("UNIT", "different"),
            ("EXIT_CODE", "killed"),
            ("EXIT_STATUS", "2"),
        ] {
            let mut replacement = exit.clone();
            replacement[k] = json!(v);
            assert!(f.check_history(&joined(&refusal, &replacement)).is_err());
        }
        assert!(f.check_history(&readback(refusal.to_string())).is_err());
        assert!(f.check_history(&readback(exit.to_string())).is_err());
    }

    #[test]
    #[ignore = "read-only observation of the exact retained dev-laptop unit; never invokes continuation"]
    fn retained_keeper_actual_read_only() {
        let f = RETAINED;
        let before = f.current().unwrap();
        let history = f.history().unwrap();
        println!(
            "before={}\nhistory={}",
            serde_json::to_string(&before).unwrap(),
            serde_json::to_string(&history).unwrap()
        );
        f.check_current(&before).unwrap();
        f.check_history(&history).unwrap();
        let later = f.current().unwrap();
        println!("later={}", serde_json::to_string(&later).unwrap());
        f.check_current(&later).unwrap();
    }
}
