# EasyTier-Zoned

基于 [EasyTier](https://github.com/EasyTier/EasyTier) `main`（v2.7.1+ Nightly）维护的轻侵入定制分支（`zoned`），在保持与上游协议和测试用例完全兼容的前提下，引入节点逻辑区域（`zone`）与**跨区域指定优化中继路由**能力。

## 核心特性

1. **节点属性 `zone`**：同一虚拟网段内可划分多个区域（如 `cn`、`hk`、`jp`、`us`），通过现有 OSPF `RoutePeerInfo` 自动同步至全网（Protobuf 字段号 `100+`，避免与上游冲突）。
2. **跨区指定优化中继（`zone_routes`）**：
   - 可人为规定特定区域对必须经过指定优化中继节点（按 `hostname` 列表指定主备优先级，例如 `cn <-> hk` 走 `opt-hk-1, opt-hk-2`，`cn <-> jp` 走 `opt-jp-1`）。
   - **默认允许直连**：未配置限制规则的区域对（例如 `hk <-> jp`）以及同区域内节点（`cn <-> cn`）默认保持直连与 P2P 打洞。
   - **严格防串线与防环路**：采用两阶段分层 OSPF 图（`PreRelay -> PostRelay`），杜绝 `cn -> jp` 经由 `hk` 节点绕行串线，并保证多跳拓扑下逐跳无环。
   - **支持严格模式 / 降级兜底**：每条规则支持 `strict = true`（默认，指定中继全挂时 Fail-Closed 不泄露流量）或 `strict = false`（指定中继全挂时才降级回退）。
3. **两种统一下发模式（无需每台客户端手工抄写规则）**：
   - **方案 A（OSPF 权威节点广播）**：在 1～2 台核心权威节点（持有 `network_secret`）配置 `[[zone_route]]` 并开启 `--zone-policy-authority`（可选 `--zone-policy-version 2`），权威节点会通过 `network_secret` 计算 HMAC-SHA256 签名并随 OSPF 广播给全网；其他业务节点只需配 `--zone cn` 即可自动生效，多权威并存时按版本号最高者确定性生效，拒绝伪造签名和临时凭证节点发布。
   - **方案 B（Web 中心化网络统一配发）**：在 `easytier-web` 的中心化网络「设置」页配置一次 `zone_routes`，保存后自动编译下发到该网络所有成员，每个成员只需设置自己的 `zone`。
4. **与原版 EasyTier 节点共存**：
   - Protobuf 扩展字段使用 `200+` 号段且不改动数据面封装，原版节点可安全共存、不会断连或报错。
   - 原版节点在 `easytier-zoned` 视角下 `zone = None`（不分组），可与各区域节点正常直连互通；**优化中继节点（如 `opt-hk`）甚至可以直接跑原版 EasyTier**（按 `hostname` 匹配）。
   - 仅需要按区域策略强制走优化中继的业务节点本身需运行 `easytier-zoned`。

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

# 运行 Zone 单元测试与分层 OSPF 路由测试
mise exec -- cargo test -p easytier-core --lib config::zone
mise exec -- cargo test -p easytier-core --lib peers::zone_policy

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
