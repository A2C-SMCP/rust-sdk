//! Computer 侧回房策略适配测试（#321 / 父 #267）。
//!
//! 原 `src/office_rejoin.rs` 的镜像实现已删除，策略收敛到 `smcp::utils::office_rejoin`；
//! 本文件保留原 Computer 单元测试的断言，验证 `ComputerError` 的适配口径与公共曲线/预算一致。

use smcp::utils::office_rejoin::{
    backoff_delay, retry_fits_budget, RejoinError, RejoinVerdict, OFFICE_REJOIN_BACKOFF_MAX,
    TRANSIENT_ROOM_CONFLICT_CODES,
};
use smcp_computer::errors::ComputerError;
use std::time::Duration;

fn rejection(code: i64) -> ComputerError {
    ComputerError::ProtocolRejection {
        code,
        message: "rejected".to_string(),
        details: None,
    }
}

#[test]
fn backoff_curve_doubles_then_caps() {
    assert_eq!(backoff_delay(0), Duration::from_secs(1));
    assert_eq!(backoff_delay(1), Duration::from_secs(1));
    assert_eq!(backoff_delay(2), Duration::from_secs(2));
    assert_eq!(backoff_delay(3), Duration::from_secs(4));
    assert_eq!(backoff_delay(4), Duration::from_secs(8));
    assert_eq!(backoff_delay(100), Duration::from_secs(8));
    assert_eq!(backoff_delay(u32::MAX), OFFICE_REJOIN_BACKOFF_MAX);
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
    for &code in TRANSIENT_ROOM_CONFLICT_CODES {
        assert_eq!(
            rejection(code).rejoin_verdict(),
            RejoinVerdict::TransientConflict,
            "code {code} 是重连恢复路径上的瞬态冲突，必须可重试"
        );
    }
    for code in [400, 4008, 4019, 4102, 4103, 4104, 4105, 4106, 9999] {
        assert_eq!(
            rejection(code).rejoin_verdict(),
            RejoinVerdict::Permanent,
            "code {code} 重试不改变结果，必须判定为永久失败"
        );
    }
}

#[test]
fn connection_errors_are_interrupted() {
    assert_eq!(
        ComputerError::ConnectionError("reset".to_string()).rejoin_verdict(),
        RejoinVerdict::Interrupted
    );
    // ACK 超时 / 坏形状 / 普通 Socket.IO 错误仍是永久失败（与 Agent 同口径）。
    assert_eq!(
        ComputerError::SocketIoError("closed".to_string()).rejoin_verdict(),
        RejoinVerdict::Permanent
    );
    assert_eq!(
        ComputerError::TimeoutError("timeout".to_string()).rejoin_verdict(),
        RejoinVerdict::Permanent
    );
    assert_eq!(
        ComputerError::ProtocolError("unrecognized ack".to_string()).rejoin_verdict(),
        RejoinVerdict::Permanent
    );
}
