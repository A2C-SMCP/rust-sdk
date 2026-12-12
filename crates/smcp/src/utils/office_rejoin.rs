//! 回房策略的公共单一权威 / Shared office-rejoin policy (single source of truth).
//!
//! 背景 / Why：Agent 与 Computer 在「传输层重连后重放 `server:join_office`」上共享同一套纯策略
//! ——可重试码白名单、退避曲线、预算判据与失败裁决。此前 Computer 侧逐字镜像 Agent 侧
//! （`smcp-computer/src/office_rejoin.rs` 的注释明确要求两侧同步），曲线或白名单一旦单边漂移，
//! 同一服务端裁决就会在两端得出不同结论（#240 / #267）。本模块收敛为唯一实现，两侧只保留
//! 「错误类型 → [`RejoinErrorKind`]」的薄适配。
//!
//! 协议依据 / Protocol：`error-handling.md` §Room Full（`4101`）与 §建议的重试策略——仅当本端
//! **刚经历传输层重连**时，`4101` 才可做**有界**退避重试；首次入房撞上视为永久冲突。`computer.md`
//! 明确「退避算法与本地错误恢复属于 SDK guidance」。协议不定义本模块的接口形态（SDK 自治），
//! 本模块只固化其行为口径。
//!
//! 行为约束 / Behavior：`attempt` 自 1 起，退避曲线 `1s → 2s → 4s → 8s` 后封顶；预算约束
//! 「下一次尝试的起始时刻」（`elapsed + delay ≤ budget`，端点算放得下）；只有 `4101` 是瞬态冲突；
//! 连接级失效（[`RejoinVerdict::Interrupted`]）不重试但保留重放意图；其它一律永久失败。
//!
//! 前置分流 / Caller-level pre-classification：连接级失效的**处置**由调用方决定——Computer 在进入
//! 本分类前已把 `emit_with_ack` 的发送失败映射为 `JoinOfficeFailure::Interrupted`（保留重放意图）；
//! Agent 的同类失败经 transport 层成为 `SmcpAgentError::Network`，在本分类中归
//! [`RejoinErrorKind::Other`] → 永久失败。两端该前置层的差异是既有行为（#321 行为不变），本模块
//! 只统一分类口径，不改变它；若要收敛该差异，须单独裁决并同步更新「意图去留」语义。

use std::time::Duration;

use crate::error_codes;

/// 恢复路径上**可退避重试**的协议码白名单：`4101 Room Full`（本 role 席位被占）。
///
/// 该码的**瞬态**成因只可能出现在「传输层重连后的恢复路径」上——静默断线使服务端仍持有本客户端的
/// 旧会话，新会话必然撞上「每 role 一席」检查（协议 `error-handling.md` §4101、`room-model.md`
/// §静默断线与会话回收）。首次入房不存在这一窗口（此前本客户端无会话）。
///
/// **`4105` 已转预留码**（protocol#66）：收到即按协议违规处理，绝不臆断重试；`4106 Already In Room`
/// 只由客户端自身状态错误产生，同样不重试。
pub const TRANSIENT_ROOM_CONFLICT_CODES: &[i64] = &[error_codes::ROOM_FULL as i64];

/// 回房重试的**初始退避间隔**（1s）。
pub const OFFICE_REJOIN_BACKOFF_INITIAL: Duration = Duration::from_secs(1);

/// 回房重试的**退避封顶**（8s）。
pub const OFFICE_REJOIN_BACKOFF_MAX: Duration = Duration::from_secs(8);

/// 回房单次重放的裁决分类 / verdict classification of a single rejoin replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejoinVerdict {
    /// 瞬态冲突（仅 `4101`）：服务端可能尚未回收旧会话，可在**预算内**退避重试。
    TransientConflict,
    /// 绑定调用的 namespace 已失效。Close/Connect 接管下一状态；本次既不重试，
    /// 也不得清除等待该生命周期事件的重放意图。
    Interrupted,
    /// 永久失败：其它协议码、未获裁决（形状不认识）或普通发送错误。
    Permanent,
}

/// 回房失败错误的**跨 crate 统一类别** / crate-agnostic kind of a rejoin failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejoinErrorKind {
    /// 传输层连接失效（绑定会话已失效）/ transport-level connection loss.
    Connection,
    /// 对端协议拒绝，携带原始协议码 / peer protocol rejection with its raw code.
    Protocol(i64),
    /// 其它：ACK 超时、坏形状、普通发送失败等 / anything else (timeout, malformed ack, …).
    Other,
}

/// 判定单次回房失败的裁决 / Classify a single rejoin failure.
///
/// Only [`TRANSIENT_ROOM_CONFLICT_CODES`] permit retry in the same session. A bound replay
/// call's connection error denotes session invalidation, not a server rejection: leave intent
/// handling to the reason-bearing lifecycle event. Unknown ACKs, timeouts, and ordinary send
/// failures remain permanent failures for this attempt.
pub fn classify_rejoin_error(kind: RejoinErrorKind) -> RejoinVerdict {
    match kind {
        RejoinErrorKind::Connection => RejoinVerdict::Interrupted,
        RejoinErrorKind::Protocol(code) if TRANSIENT_ROOM_CONFLICT_CODES.contains(&code) => {
            RejoinVerdict::TransientConflict
        }
        _ => RejoinVerdict::Permanent,
    }
}

/// SDK 错误 → 回房类别的适配 / Adapter from an SDK error to a rejoin error kind.
///
/// Agent 与 Computer 各自的错误类型实现本 trait；**裁决本身只在本模块**（单一权威），
/// 实现方不得复制白名单、曲线或预算判据。
pub trait RejoinError {
    /// 本错误的回房类别 / this error's rejoin kind.
    fn rejoin_error_kind(&self) -> RejoinErrorKind;

    /// 本错误的回房裁决（默认委托 [`classify_rejoin_error`]）。
    fn rejoin_verdict(&self) -> RejoinVerdict {
        classify_rejoin_error(self.rejoin_error_kind())
    }
}

/// 第 `attempt` 次尝试失败后的退避延迟（`attempt` 自 1 起）：`1s → 2s → 4s → 8s`，此后封顶 8s。
///
/// 曲线归 SDK 自治（协议 `error-handling.md` §建议的重试策略）；对外可配的是**总预算**。
pub fn backoff_delay(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(3);
    let delay = OFFICE_REJOIN_BACKOFF_INITIAL.saturating_mul(1u32 << shift);
    delay.min(OFFICE_REJOIN_BACKOFF_MAX)
}

/// 预算判据：退避后再发起一次尝试是否仍落在预算内。
///
/// 预算约束的是**尝试起始时刻**（`elapsed + delay ≤ budget`），故单次尝试自身的耗时不计入预算——
/// 总耗时上界 ≈ 预算 + 单次 `server:join_office` 的 ack 等待上限。这样默认预算 60s 在覆盖 socket.io
/// 默认最长回收窗口 45s（`ping_interval(25) + ping_timeout(20)`）之后仍留有一次尝试的余量。
pub fn retry_fits_budget(elapsed: Duration, delay: Duration, budget: Duration) -> bool {
    elapsed.saturating_add(delay) <= budget
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whitelist_contains_only_4101() {
        assert_eq!(TRANSIENT_ROOM_CONFLICT_CODES, [4101].as_slice());
    }

    #[test]
    fn backoff_curve_doubles_then_caps() {
        assert_eq!(backoff_delay(0), Duration::from_secs(1));
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(4));
        assert_eq!(backoff_delay(4), Duration::from_secs(8));
        assert_eq!(backoff_delay(100), Duration::from_secs(8));
        assert_eq!(backoff_delay(u32::MAX), Duration::from_secs(8));
    }

    #[test]
    fn retry_budget_constrains_next_attempt_start() {
        // 0 预算 = 单次尝试：任何退避都放不下。
        assert!(!retry_fits_budget(
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::ZERO
        ));
        // 边界：elapsed + delay == budget 仍算放得下。
        assert!(retry_fits_budget(
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(1)
        ));
        assert!(!retry_fits_budget(
            Duration::from_millis(1),
            Duration::from_secs(1),
            Duration::from_secs(1)
        ));
        // 默认预算下的最后一档：52s + 8s 放得下，53s + 8s 放不下。
        assert!(retry_fits_budget(
            Duration::from_secs(52),
            Duration::from_secs(8),
            Duration::from_secs(60)
        ));
        assert!(!retry_fits_budget(
            Duration::from_secs(53),
            Duration::from_secs(8),
            Duration::from_secs(60)
        ));
        // 饱和运算：不 panic。
        assert!(retry_fits_budget(
            Duration::MAX,
            Duration::MAX,
            Duration::MAX
        ));
    }

    #[test]
    fn only_4101_is_transient() {
        assert_eq!(
            classify_rejoin_error(RejoinErrorKind::Protocol(4101)),
            RejoinVerdict::TransientConflict
        );
        for code in [400, 403, 4008, 4019, 4102, 4103, 4104, 4105, 4106, 4299, -1] {
            assert_eq!(
                classify_rejoin_error(RejoinErrorKind::Protocol(code)),
                RejoinVerdict::Permanent,
                "code {code} must not be retried"
            );
        }
        assert_eq!(
            classify_rejoin_error(RejoinErrorKind::Connection),
            RejoinVerdict::Interrupted
        );
        assert_eq!(
            classify_rejoin_error(RejoinErrorKind::Other),
            RejoinVerdict::Permanent
        );
    }
}
