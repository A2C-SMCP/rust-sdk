//! 跨 crate 回房策略一致性（#321 / 父 #267）。
//!
//! 策略本体只有 `smcp::utils::office_rejoin` 一份；本测试确保 Agent 与 Computer 的
//! 错误 → 裁决适配在**同一输入**上逐点一致（协议码 → 裁决、连接失效 → 中断、其它 → 永久），
//! 防止单边漂移。任一侧新增或改动映射时，这里必须先红。

use smcp::utils::office_rejoin::{
    backoff_delay, retry_fits_budget, RejoinError, RejoinVerdict, OFFICE_REJOIN_BACKOFF_INITIAL,
    OFFICE_REJOIN_BACKOFF_MAX, TRANSIENT_ROOM_CONFLICT_CODES,
};
use smcp_agent::error::SmcpAgentError;
use smcp_agent::protocol_error::SmcpProtocolError;
use smcp_computer::errors::ComputerError;
use std::time::Duration;

/// Agent 侧的协议拒绝错误（复用生产构造路径）。
fn agent_protocol(code: i64) -> SmcpAgentError {
    let payload = smcp::ErrorPayload::new(code, "rejected");
    SmcpAgentError::Protocol(Box::new(SmcpProtocolError::from_error_payload(&payload)))
}

/// Computer 侧的协议拒绝错误。
fn computer_protocol(code: i64) -> ComputerError {
    ComputerError::ProtocolRejection {
        code,
        message: "rejected".to_string(),
        details: None,
    }
}

#[test]
fn protocol_codes_classify_identically_across_crates() {
    for code in [
        400, 403, 4008, 4019, 4101, 4102, 4103, 4104, 4105, 4106, 4299, -1,
    ] {
        assert_eq!(
            agent_protocol(code).rejoin_verdict(),
            computer_protocol(code).rejoin_verdict(),
            "code {code} 在 Agent / Computer 两侧必须同判"
        );
    }
    // 白名单本身也逐码同判：4101 可重试，两 crate 都必须如此。
    for &code in TRANSIENT_ROOM_CONFLICT_CODES {
        assert_eq!(
            agent_protocol(code).rejoin_verdict(),
            RejoinVerdict::TransientConflict
        );
        assert_eq!(
            computer_protocol(code).rejoin_verdict(),
            RejoinVerdict::TransientConflict
        );
    }
}

#[test]
fn connection_and_other_errors_classify_identically_across_crates() {
    assert_eq!(
        SmcpAgentError::connection("lost").rejoin_verdict(),
        ComputerError::ConnectionError("lost".to_string()).rejoin_verdict()
    );
    assert_eq!(
        SmcpAgentError::connection("lost").rejoin_verdict(),
        RejoinVerdict::Interrupted
    );
    assert_eq!(
        SmcpAgentError::Timeout.rejoin_verdict(),
        ComputerError::TimeoutError("timeout".to_string()).rejoin_verdict()
    );
    assert_eq!(
        SmcpAgentError::Timeout.rejoin_verdict(),
        RejoinVerdict::Permanent
    );
    // 非连接、非协议码的普通失败两侧同为永久。
    assert_eq!(
        SmcpAgentError::invalid_event("bogus").rejoin_verdict(),
        ComputerError::ProtocolError("unrecognized ack".to_string()).rejoin_verdict()
    );
    // 分类层：普通发送失败（Agent `Network` / Computer `SocketIoError`）两侧都判永久。
    // ⚠️ 连接级失效的「意图去留」由调用方**前置分流**（Computer 在分类前归 Interrupted；
    // Agent 的同类失败是 `Network` → 永久）。该前置差异是既有行为（#321 不改变），
    // 本断言只钉住分类口径，防止把 `Network` 误并入 `Connection`。
    assert_eq!(
        SmcpAgentError::Network(Box::new(tf_rust_socketio::Error::IncompletePacket()))
            .rejoin_verdict(),
        ComputerError::SocketIoError("closed".to_string()).rejoin_verdict()
    );
    assert_eq!(
        SmcpAgentError::Network(Box::new(tf_rust_socketio::Error::IncompletePacket()))
            .rejoin_verdict(),
        RejoinVerdict::Permanent
    );
}

#[test]
fn shared_curve_and_budget_are_the_single_source() {
    assert_eq!(backoff_delay(1), OFFICE_REJOIN_BACKOFF_INITIAL);
    assert_eq!(backoff_delay(4), OFFICE_REJOIN_BACKOFF_MAX);
    assert_eq!(backoff_delay(u32::MAX), OFFICE_REJOIN_BACKOFF_MAX);
    // 预算端点包含：默认曲线的最后一档仍被允许。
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
}
