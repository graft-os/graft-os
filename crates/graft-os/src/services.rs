use crate::fsx;
use graft::lang::eval::ServiceSpec;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledService {
    pub name: String,
    pub description: String,
    pub exec: String,
    pub restart: String,
    pub after: Vec<String>,
    pub enabled: bool,
}

/// Topologically sorts declarative services by `after = [...]`, catching missing
/// dependencies and circular service graphs at build time!
pub fn compile_services(
    services: &BTreeMap<String, ServiceSpec>,
) -> Result<Vec<CompiledService>, String> {
    // Validate `after` references for enabled services
    for (name, svc) in services {
        if !matches!(svc.restart.as_str(), "no" | "on-failure" | "always") {
            return Err(format!(
                "service '{}' has invalid restart policy '{}' (expected 'no', 'on-failure', or 'always')",
                name, svc.restart
            ));
        }
        if svc.enabled {
            for dep in &svc.after {
                match services.get(dep) {
                    None => {
                        return Err(format!(
                            "service '{}' depends on unknown service '{}' in `after`",
                            name, dep
                        ));
                    }
                    Some(target) if !target.enabled => {
                        return Err(format!(
                            "service '{}' depends on disabled service '{}' in `after`",
                            name, dep
                        ));
                    }
                    _ => {}
                }
            }
        }
    }

    // Kahn's topological sort with deterministic alphabetical tie-breaking
    let mut visited = BTreeSet::new();
    let mut visiting = Vec::new();
    let mut ordered = Vec::new();

    for name in services.keys() {
        topo_visit(name, services, &mut visited, &mut visiting, &mut ordered)?;
    }

    Ok(ordered)
}

fn topo_visit(
    name: &str,
    services: &BTreeMap<String, ServiceSpec>,
    visited: &mut BTreeSet<String>,
    visiting: &mut Vec<String>,
    out: &mut Vec<CompiledService>,
) -> Result<(), String> {
    if visited.contains(name) {
        return Ok(());
    }
    if let Some(pos) = visiting.iter().position(|n| n == name) {
        let mut cycle: Vec<&str> = visiting[pos..].iter().map(String::as_str).collect();
        cycle.push(name);
        return Err(format!(
            "circular service dependency: {} (each service starts `after` the next)",
            cycle.join(" -> ")
        ));
    }
    visiting.push(name.to_string());

    if let Some(svc) = services.get(name) {
        for dep in &svc.after {
            if services.contains_key(dep) {
                topo_visit(dep, services, visited, visiting, out)?;
            }
        }
        out.push(CompiledService {
            name: svc.name.clone(),
            description: svc.description.clone(),
            exec: svc.exec.clone(),
            restart: svc.restart.clone(),
            after: svc.after.clone(),
            enabled: svc.enabled,
        });
    }

    visiting.pop();
    visited.insert(name.to_string());
    Ok(())
}

/// Writes `/etc/graft/services.json`, per-service runner scripts `/etc/graft/services/<name>.sh`,
/// and the in-OS service manager control CLI `/usr/local/bin/graft-ctl`.
pub fn install_services_into_rootfs(
    rootfs: &Path,
    compiled: &[CompiledService],
) -> Result<(), String> {
    let svc_dir = rootfs.join("etc/graft/services");
    fs::create_dir_all(&svc_dir).map_err(|e| format!("mkdir services dir: {}", e))?;
    fs::create_dir_all(rootfs.join("var/log/graft"))
        .map_err(|e| format!("mkdir /var/log/graft: {}", e))?;
    fs::create_dir_all(rootfs.join("run/graft-sv"))
        .map_err(|e| format!("mkdir /run/graft-sv: {}", e))?;

    let json = serde_json::to_string_pretty(compiled)
        .map_err(|e| format!("serialize services.json: {}", e))?;
    fsx::write(rootfs.join("etc/graft/services.json"), json + "\n")
        .map_err(|e| format!("write services.json: {}", e))?;

    // Write startup manifest order for POSIX /init & graft-ctl
    let mut order_txt = String::new();
    for svc in compiled {
        let runner_path = svc_dir.join(format!("{}.sh", svc.name));
        let script = format!(
            "#!/bin/sh\n# {} (restart={})\nexec /bin/sh -c '{}'\n",
            svc.description,
            svc.restart,
            svc.exec.replace('\'', "'\\''")
        );
        fsx::write(&runner_path, script)
            .map_err(|e| format!("write service runner {}: {}", svc.name, e))?;
        let _ = fs::set_permissions(&runner_path, fs::Permissions::from_mode(0o755));

        order_txt.push_str(&format!(
            "{}|{}|{}|{}\n",
            svc.name,
            if svc.enabled { "enabled" } else { "disabled" },
            svc.restart,
            svc.description
        ));
    }
    fsx::write(rootfs.join("etc/graft/services.list"), order_txt)
        .map_err(|e| format!("write services.list: {}", e))?;

    // Install `/usr/local/bin/graft-ctl` so users inside GraftOS can inspect/start/stop/logs services!
    let ctl_path = rootfs.join("usr/local/bin/graft-ctl");
    let ctl_script = r#"#!/bin/sh
set -eu
SV_DIR="/etc/graft/services"
RUN_DIR="/run/graft-sv"
LOG_DIR="/var/log/graft"
mkdir -p "$RUN_DIR" "$LOG_DIR"

start_svc() {
  name="$1"
  restart="$2"
  runner="$SV_DIR/$name.sh"
  if [ ! -x "$runner" ]; then
    echo "graft-ctl: unknown service '$name'" >&2
    return 1
  fi
  if [ "$restart" = "no" ]; then
    if "$runner" >>"$LOG_DIR/$name.log" 2>&1; then
      echo "exited(ok)" > "$RUN_DIR/$name.state"
    else
      echo "failed" > "$RUN_DIR/$name.state"
      return 1
    fi
  else
    if command -v setsid >/dev/null 2>&1; then
      setsid "$runner" >>"$LOG_DIR/$name.log" 2>&1 </dev/null &
    else
      "$runner" >>"$LOG_DIR/$name.log" 2>&1 </dev/null &
    fi
    pid=$!
    echo "$pid" > "$RUN_DIR/$name.pid"
    echo "running" > "$RUN_DIR/$name.state"
  fi
}

stop_svc() {
  name="$1"
  # Mark stopped *before* signalling so a supervisor does not restart it.
  echo "stopped" > "$RUN_DIR/$name.state"
  if [ -f "$RUN_DIR/$name.pid" ]; then
    pid="$(cat "$RUN_DIR/$name.pid")"
    kill -TERM -- "-$pid" 2>/dev/null || kill "$pid" 2>/dev/null || true
    rm -f "$RUN_DIR/$name.pid"
  fi
}

# Running under the Rust PID 1 (graft-init)? Then ask it, so services stay supervised.
under_graft_init() {
  [ -f "$RUN_DIR/.graft-init" ] && [ "$(cat "$RUN_DIR/.graft-init" 2>/dev/null)" = "1" ]
}

request() {
  name="$1"
  action="$2"
  if [ ! -x "$SV_DIR/$name.sh" ]; then
    echo "graft-ctl: unknown service '$name'" >&2
    exit 1
  fi
  echo "$action" > "$RUN_DIR/$name.want"
  kill -HUP 1
}

power() {
  sig="$1"
  fallback="$2"
  if under_graft_init; then
    kill "-$sig" 1
  else
    "$fallback" -f
  fi
}

cmd="${1:-status}"
case "$cmd" in
  status|list)
    printf "%-18s %-10s %-12s %s\n" "SERVICE" "CONFIG" "STATE" "DESCRIPTION"
    if [ -f /etc/graft/services.list ]; then
      while IFS='|' read -r name cfg restart desc; do
        [ -z "$name" ] && continue
        st="stopped"
        [ -f "$RUN_DIR/$name.state" ] && st="$(cat "$RUN_DIR/$name.state")"
        if [ "$st" = "running" ] && [ -f "$RUN_DIR/$name.pid" ]; then
          pid="$(cat "$RUN_DIR/$name.pid")"
          if ! kill -0 "$pid" 2>/dev/null; then
            st="exited"
          fi
        fi
        printf "%-18s %-10s %-12s %s\n" "$name" "$cfg" "$st" "$desc"
      done < /etc/graft/services.list
    fi
    ;;
  boot)
    if [ -f /etc/graft/services.list ]; then
      while IFS='|' read -r name cfg restart desc; do
        [ -z "$name" ] && continue
        if [ "$cfg" = "enabled" ]; then
          if start_svc "$name" "$restart"; then
            echo "  [ OK ] $name ($desc)"
          else
            echo "  [FAIL] $name ($desc)"
          fi
        else
          echo "disabled" > "$RUN_DIR/$name.state"
        fi
      done < /etc/graft/services.list
    fi
    ;;
  start)
    name="${2:?usage: graft-ctl start <service>}"
    if under_graft_init; then request "$name" start; echo "Requested start of $name"; exit 0; fi
    restart="$(awk -F'|' -v n="$name" '$1==n{print $3}' /etc/graft/services.list)"
    start_svc "$name" "${restart:-always}"
    echo "Started $name"
    ;;
  stop)
    name="${2:?usage: graft-ctl stop <service>}"
    if under_graft_init; then request "$name" stop; echo "Requested stop of $name"; exit 0; fi
    stop_svc "$name"
    echo "Stopped $name"
    ;;
  restart)
    name="${2:?usage: graft-ctl restart <service>}"
    if under_graft_init; then request "$name" restart; echo "Requested restart of $name"; exit 0; fi
    stop_svc "$name"
    restart="$(awk -F'|' -v n="$name" '$1==n{print $3}' /etc/graft/services.list)"
    start_svc "$name" "${restart:-always}"
    echo "Restarted $name"
    ;;
  logs)
    name="${2:?usage: graft-ctl logs <service> [-f]}"
    if [ ! -x "$SV_DIR/$name.sh" ]; then
      echo "graft-ctl: unknown service '$name'" >&2
      exit 1
    fi
    if [ "${3:-}" = "-f" ]; then
      touch "$LOG_DIR/$name.log"
      exec tail -f "$LOG_DIR/$name.log"
    fi
    cat "$LOG_DIR/$name.log" 2>/dev/null || echo "(no logs for $name)"
    ;;
  reboot) power TERM reboot ;;
  poweroff) power USR2 poweroff ;;
  halt) power USR1 halt ;;
  *)
    echo "Usage: graft-ctl {status|list|boot|start|stop|restart|logs [-f]|reboot|poweroff|halt} [service]" >&2
    exit 1
    ;;
esac
"#;
    fsx::write(&ctl_path, ctl_script).map_err(|e| format!("write graft-ctl: {}", e))?;
    let _ = fs::set_permissions(&ctl_path, fs::Permissions::from_mode(0o755));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_svc(name: &str, after: &[&str], enabled: bool) -> ServiceSpec {
        ServiceSpec {
            name: name.into(),
            description: format!("svc {}", name),
            exec: "/bin/true".into(),
            restart: "no".into(),
            after: after.iter().map(|s| s.to_string()).collect(),
            enabled,
        }
    }

    #[test]
    fn test_service_topological_sort() {
        let mut map = BTreeMap::new();
        map.insert("app".into(), mk_svc("app", &["net", "log"], true));
        map.insert("log".into(), mk_svc("log", &["net"], true));
        map.insert("net".into(), mk_svc("net", &[], true));

        let ordered = compile_services(&map).expect("must sort");
        let names: Vec<&str> = ordered.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["net", "log", "app"]);
    }

    #[test]
    fn test_service_cycle_detection() {
        let mut map = BTreeMap::new();
        map.insert("a".into(), mk_svc("a", &["b"], true));
        map.insert("b".into(), mk_svc("b", &["a"], true));

        let err = compile_services(&map).expect_err("must reject cycle");
        assert!(err.contains("circular service dependency"));
    }
}
