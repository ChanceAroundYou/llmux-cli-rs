#!/usr/bin/env python3
"""llmux 资源监控采样器。

独立容器运行，每 INTERVAL_SECS 采一行 CSV 追加到 LOG_DIR/metrics.log.<日期>。
超阈值打 WARN 行（内存 / CPU / 宿主机 load / llmux fd 数）。
旧文件按 METRICS_RETAIN_DAYS 天清理。

采集来源（全部 /proc，零第三方依赖）：
- llmux 容器：读 /sys/class/hwmon 或 cgroup；容器模式下通过 docker stats API 不可行
  （无 docker CLI），所以采样器跑在 host network + 挂载 /proc？—— 不行，OpenWrt 无特权需求。
  实际方案：容器挂载宿主机 /proc（只读）+ 目标容器 PID 通过 /proc 枚举 cmdline 定位。
"""
import os
import sys
import time
import glob
import datetime

INTERVAL = float(os.environ.get("MONITOR_INTERVAL_SECS", "2"))
RETAIN_DAYS = int(os.environ.get("MONITOR_RETAIN_DAYS", "7"))
LOG_DIR = os.environ.get("LOG_DIR", "/data/llmux-metrics")
TARGET_PROC = os.environ.get("MONITOR_TARGET_PROC", "llmux")
MEM_WARN_MB = float(os.environ.get("MONITOR_MEM_WARN_MB", "600"))
CPU_WARN_PCT = float(os.environ.get("MONITOR_CPU_WARN_PCT", "50"))
LOAD_WARN = float(os.environ.get("MONITOR_LOAD_WARN", "2.0"))
FD_WARN = int(os.environ.get("MONITOR_FD_WARN", "500"))

# 宿主机 /proc 挂载点（容器内只读）
HOST_PROC = os.environ.get("MONITOR_HOST_PROC", "/host-proc")

def find_target_pid():
    """在 /proc 里找 cmdline 含 TARGET_PROC 的进程（排除本采样器自己）。"""
    me = os.getpid()
    for pid_dir in os.listdir(HOST_PROC):
        if not pid_dir.isdigit():
            continue
        pid = int(pid_dir)
        if pid == me:
            continue
        try:
            with open(f"{HOST_PROC}/{pid_dir}/cmdline", "rb") as f:
                cmd = f.read().decode("utf-8", "replace")
            if TARGET_PROC in cmd and "monitor" not in cmd:
                return pid
        except (OSError, ValueError):
            continue
    return None

def read_stat(pid):
    """读 /proc/<pid>/stat：utime, stime, starttime, num_threads, fd 数。"""
    try:
        with open(f"{HOST_PROC}/{pid}/stat") as f:
            parts = f.read().split()
        # 字段索引从 0 开始：pid=0, comm=1, state=2, ppid=3, ...
        utime = int(parts[13])
        stime = int(parts[14])
        starttime = int(parts[21])
        num_threads = int(parts[19])
        return utime, stime, starttime, num_threads
    except (OSError, IndexError, ValueError):
        return None

def read_status(pid):
    """VmRSS, Threads, fd 计数。"""
    rss_kb = None
    threads = None
    try:
        with open(f"{HOST_PROC}/{pid}/status") as f:
            for line in f:
                if line.startswith("VmRSS:"):
                    rss_kb = int(line.split()[1])
                elif line.startswith("Threads:"):
                    threads = int(line.split()[1])
    except (OSError, ValueError):
        pass
    fd_count = 0
    try:
        fd_count = len(os.listdir(f"{HOST_PROC}/{pid}/fd"))
    except OSError:
        pass
    return rss_kb, threads, fd_count

def read_loadavg():
    try:
        with open("/proc/loadavg") as f:
            return f.read().split()[:3]
    except OSError:
        return ["?", "?", "?"]

def read_disk():
    try:
        st = os.statvfs(LOG_DIR)
        total_gb = st.f_blocks * st.f_frsize / 1e9
        free_gb = st.f_bavail * st.f_frsize / 1e9
        return f"{total_gb:.1f}G", f"{free_gb:.1f}G"
    except OSError:
        return "?", "?"

def main():
    os.makedirs(LOG_DIR, exist_ok=True)
    prev_cpu = None  # (utime+stime, wall_time)
    hz = os.sysconf("SC_CLK_TCK")
    print(f"[monitor] start: interval={INTERVAL}s retain={RETAIN_DAYS}d target={TARGET_PROC} "
          f"mem_warn={MEM_WARN_MB}MB cpu_warn={CPU_WARN_PCT}% load_warn={LOAD_WARN} fd_warn={FD_WARN}", flush=True)

    while True:
        now = datetime.datetime.now()
        date_str = now.strftime("%Y-%m-%d")
        path = f"{LOG_DIR}/metrics.log.{date_str}"
        pid = find_target_pid()

        # 清理旧文件
        cutoff = time.time() - RETAIN_DAYS * 86400
        for f in glob.glob(f"{LOG_DIR}/metrics.log.*"):
            try:
                if os.path.getmtime(f) < cutoff:
                    os.remove(f)
            except OSError:
                pass

        if pid is None:
            line = f"{now.isoformat(timespec='seconds')} TARGET_GONE pid={TARGET_PROC} not found"
            with open(path, "a") as f:
                f.write(line + "\n")
            print(f"[monitor] WARN {line}", flush=True)
        else:
            stat = read_stat(pid)
            rss_kb, threads, fd_count = read_status(pid)
            load = read_loadavg()
            disk_total, disk_free = read_disk()

            cpu_pct = 0.0
            if stat:
                utime, stime, _, _ = stat
                cpu_ticks = utime + stime
                wall = time.time()
                if prev_cpu:
                    prev_ticks, prev_wall = prev_cpu
                    dt = wall - prev_wall
                    if dt > 0:
                        cpu_pct = (cpu_ticks - prev_ticks) / hz / dt * 100
                prev_cpu = (cpu_ticks, wall)

            mem_mb = rss_kb / 1024 if rss_kb else 0.0
            load1 = float(load[0]) if load[0] != "?" else 0.0

            line = (f"{now.isoformat(timespec='seconds')} "
                    f"pid={pid} mem_mb={mem_mb:.1f} cpu_pct={cpu_pct:.1f} "
                    f"threads={threads} fds={fd_count} "
                    f"load={load[0]},{load[1]},{load[2]} disk={disk_free}/{disk_total}")

            warns = []
            if mem_mb > MEM_WARN_MB:
                warns.append(f"MEM_HIGH {mem_mb:.0f}MB>{MEM_WARN_MB:.0f}MB")
            if cpu_pct > CPU_WARN_PCT:
                warns.append(f"CPU_HIGH {cpu_pct:.0f}%>{CPU_WARN_PCT:.0f}%")
            if load1 > LOAD_WARN:
                warns.append(f"LOAD_HIGH {load1}>{LOAD_WARN}")
            if fd_count > FD_WARN:
                warns.append(f"FD_HIGH {fd_count}>{FD_WARN}")

            with open(path, "a") as f:
                f.write(line + "\n")
                if warns:
                    f.write(f"{now.isoformat(timespec='seconds')} WARN " + " ".join(warns) + "\n")
                    print(f"[monitor] WARN {line} | " + " ".join(warns), flush=True)

        time.sleep(INTERVAL)

if __name__ == "__main__":
    main()