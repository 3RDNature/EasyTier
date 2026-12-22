# EasyTier-Zoned

基于 [EasyTier](https://github.com/EasyTier/EasyTier) `main` 的跨区静态策略路由扩展。沿用原版 OSPF 拓扑和控制面，在业务包发送时选择中继。

## 核心特性

1. **节点属性 `zone`**：同一虚拟网段内可划分多个区域（如 `cn`、`hk`、`jp`、`us`），通过 OSPF `RoutePeerInfo` 同步。
2. **跨区指定优化中继（`zone_routes`）**：
   - 可人为规定特定区域对必须经过指定优化中继节点（按 `hostname` 列表指定主备优先级，例如 `cn <-> hk` 走 `opt-hk-1, opt-hk-2`，`cn <-> jp` 走 `opt-jp-1`）。
   - **默认允许直连**：未配置限制规则的区域对（例如 `hk <-> jp`）以及同区域内节点（`cn <-> cn`）默认保持直连与 P2P 打洞。
   - **部署条件**：使用唯一的中继主机名。按列表顺序选择源节点能直连，且在 OSPF 中声明直连目标并允许转发的中继。只支持两段直连，不规划多跳路径。建议将优化中继设为无 Zone，并让两端主动连接它。
   - **故障策略**：已有直连也不能绕过可用中继。没有可用中继时，`strict = true`（默认）阻断，`strict = false` 恢复原版路由及直连。依据拓扑变化切换，不主动探测线路质量；收敛期间可能丢包。
3. **两种统一下发模式（无需每台客户端手工抄写规则）**：
   - **方案 A（OSPF 权威节点广播）**：持有 `network_secret` 的节点配置 `[[zone_route]]` 和 `--zone-policy-authority`，其余持密钥客户端只配置 `--zone`。接收端采用通过 HMAC 校验的最高版本，同版本以较小 Peer ID 为准。修改规则时必须递增 `--zone-policy-version`（默认 1），发布更高版本的空规则可解除限制。共享密钥不区分持有者；没有密钥的临时凭证节点只使用本地或 Web 配置。
   - **方案 B（Web 中心化网络统一配发）**：在 `easytier-web` 的中心化网络「设置」页配置一次 `zone_routes`，保存后自动编译下发到该网络所有成员，每个成员只需设置自己的 `zone`。
4. **与原版 EasyTier 节点共存**：
   - 无 Zone 的原版节点可以作为直连两端的中继，无需改变数据包格式。参与分区或发布策略的受管节点需使用支持 Zone 的版本；Web 会为旧版普通中继省略不支持的字段。

验证通过的权威策略优先于 Web/TOML 静态规则，断开权威节点后在本进程内保留。重启后首次收到有效策略前使用静态规则；没有静态规则时走原版路径。需要启动即受限时应同时下发静态规则。Zone 是路由选择，不是访问控制或身份认证。

## 配置方式

### 1. TOML 配置

```toml
hostname = "cn-node-1"
zone = "cn"

[[zone_route]]
from = "cn"
to = "hk"
relays = ["opt-hk-1", "opt-hk-2"]
bidirectional = true
strict = true

[[zone_route]]
from = "cn"
to = "jp"
relays = ["opt-jp-1"]
bidirectional = true
strict = true
```

### 2. CLI 参数

```bash
easytier-core \
  --hostname cn-node-1 \
  --zone cn \
  --zone-route "cn<->hk=opt-hk-1,opt-hk-2" \
  --zone-route "cn<->jp=opt-jp-1" \
  --network-name my-net \
  --network-secret my-secret \
  -p tcp://opt-hk-1.example.com:11010
```

* `<->` 表示双向生效，`->` 表示单向生效。
* 末尾可附加 `:strict`（默认）或 `:fallback`（允许专线全挂后降级）。

## 本地开发与测试（`mise` 管理 Rust 环境）

仓库根目录包含 `mise.toml`（固定 `rust = "1.95"` 与 `protoc`）：

```bash
# 安装工具链
mise install

# 运行 Zone 配置、策略与多节点转发测试
mise exec -- cargo test -p easytier-core --lib zone

# 运行 EasyTier 核心与路由全量测试
mise exec -- cargo test -p easytier-core --lib

# 运行 Web 后端与前端测试
mise exec -- cargo test -p easytier-web --bins
pnpm --dir easytier-web/frontend-lib test
```

## 追踪 EasyTier 上游更新

本仓库将官方仓库设为 `upstream`，所有定制改动集中于独立模块（`easytier-core/src/config/zone.rs`、`easytier-core/src/peers/zone_policy.rs`）及少量极薄 Hook：

```bash
./scripts/sync-upstream.sh          # rebase 到最新 upstream/main (nightly)
./scripts/sync-upstream.sh v2.7.1   # 或指定上游 tag
```
