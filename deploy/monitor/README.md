# 监控部署说明（llmux-monitor）

独立采样容器，给 llmux 记资源日志，排查「卡住」类问题。

## 它是什么

- 每 2s 往 `/mnt/openwrt/log-archive/llmux/metrics.log.<日期>` 追加一行 CSV：
  llmux 进程内存(RSS)/CPU%/线程/fd、宿主机 load、NAS 磁盘余量。
- 超阈值额外写 `WARN` 行（内存 600MB / CPU 50% / load1 2.0 / fd 500，env 可覆盖）。
- llmux 进程找不到时写 `TARGET_GONE` 行 —— 能抓到「进程没了/被重启」。
- 旧文件 7 天自清理（脚本内做，不动 llmux 日志）。
- 零第三方依赖（纯 python 标准库 + /proc），`network_mode: host` 直接读宿主机 /proc。

## 部署（在路由器上）

```bash
# 1. 把 monitor.py 和 docker-compose.monitor.yml 放到 /root/docker/llmux/
scp deploy/monitor/monitor.py deploy/docker-compose.monitor.yml router:/root/docker/llmux/

# 2. 起容器（python:3.12-alpine 路由器上已有，无需拉取）
ssh router 'cd /root/docker/llmux && docker compose -f docker-compose.monitor.yml up -d'

# 3. 验证
ssh router 'docker logs llmux-monitor --tail 5'
ssh router 'tail -3 /mnt/openwrt/log-archive/llmux/metrics.log.$(date +%Y-%m-%d)'
```

本机读取（NAS 挂载）：`tail ~/HD/openwrt/log-archive/llmux/metrics.log.$(date +%Y-%m-%d)`

## 怎么看「卡住」

| 现象 | 查什么 |
|---|---|
| 请求挂起但资源正常 | `metrics.log` 里 llmux mem/cpu 平稳 → 矛头在上游/连接层，对照同时段 `llmux.log` 的错误行 |
| 内存持续爬升 | `WARN MEM_HIGH` 行 + 趋势 → 在途流堆积（AGENTS.md 的 StreamCapture 缓冲）或泄漏 |
| CPU 尖峰 | `WARN CPU_HIGH` 行时间戳 → 对照 llmux.log 同分钟的事件 |
| 宿主机整体卡 | `load=` 列 > 2 → 不是 llmux 的问题，是整台 KVM |
| 进程消失 | `TARGET_GONE` 行 → 容器重启/被杀，查 `docker ps` RestartCount |

## 注意

- 采样器容器本身 ~30MiB 内存 + 每 2s 一次 CIFS 写（一行 ~150B），开销可忽略。
- `MONITOR_*` 变量都可在 `/root/docker/llmux/.env` 里覆盖，改完 `docker compose -f docker-compose.monitor.yml up -d` 重建。
- 停掉：`docker compose -f docker-compose.monitor.yml down`（不影响 llmux 主服务）。