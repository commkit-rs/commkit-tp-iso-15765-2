use commkit::{ByteTransfer, Bytes, Duration, Instant, MessageBuffer, Transport, TxStatus};
use commkit_link_can::{CanFrame, CanId, Dlc};
use commkit_tp_iso_15765_2::{
    BufferedIsoTpTransport, IsoTpConfig, IsoTpError, IsoTpState, IsoTpTransport,
};
fn at(t: u64) -> Instant {
    Instant::from_ticks(t)
}
fn frame(bytes: &[u8]) -> CanFrame {
    CanFrame::new(CanId::Standard(1), false, false, false, bytes).unwrap()
}

#[test]
fn static_storage_is_used_directly_and_tx_rx_capacities_are_independent() {
    // Models references obtained from static storage by the application's startup owner.
    fn static_transport(
        tx: &'static mut Bytes<64>,
        rx: &'static mut Bytes<4>,
    ) -> BufferedIsoTpTransport<&'static mut Bytes<64>, &'static mut Bytes<4>> {
        BufferedIsoTpTransport::with_buffers(Default::default(), tx, rx).unwrap()
    }
    let tx = Box::leak(Box::new(Bytes::empty()));
    let rx = Box::leak(Box::new(Bytes::empty()));
    let tx_ptr = tx.storage_mut().as_ptr();
    let rx_ptr = rx.storage_mut().as_ptr();
    let mut t = static_transport(tx, rx);
    assert_eq!(t.tx_message_mut().unwrap().storage_mut().as_ptr(), tx_ptr);
    t.tx_message_mut().unwrap().replace(&[7; 20]).unwrap();
    t.start_tx().unwrap();
    assert_eq!(t.tx_progress(), (0, 20));
    assert!(t.tx_message_mut().is_err());
    t.packet_rx(frame(&[2, 8, 9]), at(0)).unwrap();
    assert_eq!(t.received().unwrap().as_ptr(), rx_ptr);
    let (tx, rx) = t.release();
    assert_eq!(tx.as_bytes(), &[7; 20]);
    assert_eq!(rx.as_bytes(), &[8, 9]);
}
#[test]
fn prepare_retry_and_completion_do_not_duplicate_or_advance_early() {
    let mut t = IsoTpTransport::<32, 4>::default();
    t.write(&[1; 20]).unwrap();
    let first = t.packet_tx(at(0)).unwrap();
    assert_eq!(t.packet_tx(at(1)), Some(first));
    assert_eq!(t.tx_progress(), (0, 20));
    assert_eq!(t.write(&[9]), Err(IsoTpError::Busy));
    assert_eq!(t.tx_progress(), (0, 20));
    t.packet_tx_done(first.token, at(2)).unwrap();
    assert_eq!(t.tx_progress(), (6, 20));
    assert!(t.packet_tx(at(3)).is_none());
    t.packet_rx(frame(&[0x30, 0, 1]), at(4)).unwrap();
    assert!(t.packet_tx(at(1003)).is_none());
    let cf = t.packet_tx(at(1004)).unwrap();
    t.packet_tx_done(cf.token, at(1005)).unwrap();
    assert!(t.packet_tx(at(2004)).is_none());
    let last = t.packet_tx(at(2005)).unwrap();
    assert_eq!(t.tx_status(), TxStatus::Pending);
    t.packet_tx_done(last.token, at(2010)).unwrap();
    assert_eq!(t.tx_status(), TxStatus::Complete(at(2010)));
    assert_eq!(
        t.packet_tx_done(last.token, at(2011)),
        Err(IsoTpError::UnexpectedCompletion)
    );
}
#[test]
fn sf_ff_replace_existing_work_and_stale_completion_cannot_advance_new_work() {
    let mut t = IsoTpTransport::<32, 32>::default();
    t.write(&[1; 20]).unwrap();
    let old = t.packet_tx(at(0)).unwrap();
    t.packet_rx(frame(&[0x10, 9, 1, 2, 3, 4, 5, 6]), at(1))
        .unwrap();
    assert!(t.take_events().tx_aborted);
    assert_eq!(t.tx_status(), TxStatus::Failed(IsoTpError::Replaced));
    let fc = t.packet_tx(at(2)).unwrap();
    assert_ne!(old.token, fc.token);
    assert_eq!(
        t.packet_tx_done(old.token, at(3)),
        Err(IsoTpError::UnexpectedCompletion)
    );
    assert_eq!(t.packet_tx(at(4)), Some(fc));
    t.packet_rx(frame(&[1, 9]), at(5)).unwrap();
    assert_eq!(t.received(), Some(&[9][..]));
    assert!(t.take_events().rx_replaced);
    t.packet_rx(frame(&[1, 8]), at(6)).unwrap();
    assert_eq!(t.received(), Some(&[8][..]));
    assert!(t.take_events().rx_replaced);
    assert_eq!(
        t.packet_tx_done(fc.token, at(7)),
        Err(IsoTpError::UnexpectedCompletion)
    );
}
#[test]
fn overflow_is_observable_and_ff_sends_overflow_flow_control() {
    let mut t = IsoTpTransport::<32, 4>::default();
    assert_eq!(
        t.packet_rx(frame(&[0x10, 9, 1, 2, 3, 4, 5, 6]), at(0)),
        Err(IsoTpError::MessageTooLarge)
    );
    assert!(t.take_events().rx_overflow);
    let fc = t.packet_tx(at(1)).unwrap();
    assert_eq!(fc.packet.data()[0], 0x32);
    t.packet_tx_done(fc.token, at(2)).unwrap();
    assert_eq!(t.take_error(), Some(IsoTpError::MessageTooLarge));
    assert_eq!(t.take_error(), None);
    assert!(t.received().is_none());
}
#[test]
fn configuration_and_invalid_frames_fail_without_panicking() {
    for len in 0..8 {
        let config = IsoTpConfig {
            tx_frame_size: Dlc::new(len),
            ..Default::default()
        };
        assert!(IsoTpTransport::<32, 32>::new(config).is_err());
    }
    let mut t = IsoTpTransport::<32, 32>::default();
    assert_eq!(t.write(&[]), Err(IsoTpError::EmptyMessage));
    for data in [&[0][..], &[0x10, 1, 0, 0, 0, 0, 0, 0][..], &[0x21][..]] {
        assert!(t.packet_rx(frame(data), at(0)).is_err());
    }
}
#[test]
fn physical_completion_controls_timeouts_and_async_failure() {
    let config = IsoTpConfig {
        n_a_timeout: Duration::from_ticks(10),
        n_bs_timeout: Duration::from_ticks(20),
        ..Default::default()
    };
    let mut t = IsoTpTransport::<32, 32>::new(config).unwrap();
    t.write(&[1; 20]).unwrap();
    let first = t.packet_tx(at(0)).unwrap();
    t.packet_tx_done(first.token, at(9)).unwrap();
    assert_eq!(t.poll(at(28)), IsoTpState::AwaitingFlowControl);
    t.poll(at(29));
    assert_eq!(t.tx_status(), TxStatus::Failed(IsoTpError::TimeoutBs));
    assert_eq!(t.take_error(), Some(IsoTpError::TimeoutBs));
    t.write(&[1]).unwrap();
    t.packet_tx(at(30));
    t.poll(at(40));
    assert_eq!(t.tx_status(), TxStatus::Failed(IsoTpError::TimeoutA));
    t.write(&[2]).unwrap();
    let p = t.packet_tx(at(41)).unwrap();
    t.packet_tx_failed(p.token, IsoTpError::LinkFailure)
        .unwrap();
    assert_eq!(t.tx_status(), TxStatus::Failed(IsoTpError::LinkFailure));
}
#[test]
fn wait_frames_are_bounded_and_receive_timeout_starts_after_fc_completion() {
    let config = IsoTpConfig {
        wft_max: 1,
        n_cr_timeout: Duration::from_ticks(10),
        ..Default::default()
    };
    let mut t = IsoTpTransport::<32, 32>::new(config).unwrap();
    t.write(&[1; 20]).unwrap();
    let p = t.packet_tx(at(0)).unwrap();
    t.packet_tx_done(p.token, at(1)).unwrap();
    t.packet_rx(frame(&[0x31, 0, 0]), at(2)).unwrap();
    assert_eq!(
        t.packet_rx(frame(&[0x31, 0, 0]), at(3)),
        Err(IsoTpError::WftOvrn)
    );
    t.take_error();
    t.packet_rx(frame(&[0x10, 9, 1, 2, 3, 4, 5, 6]), at(4))
        .unwrap();
    let fc = t.packet_tx(at(5)).unwrap();
    assert_eq!(t.poll(at(20)), IsoTpState::Receiving);
    t.packet_tx_done(fc.token, at(21)).unwrap();
    assert_eq!(t.poll(at(30)), IsoTpState::Receiving);
    assert_eq!(t.poll(at(31)), IsoTpState::Idle);
    assert_eq!(t.take_error(), Some(IsoTpError::TimeoutCr));
}
#[test]
fn classic_and_fd_roundtrip_at_frame_sequence_and_length_boundaries() {
    for fd in [false, true] {
        for padded in [false, true] {
            for len in [1, 6, 7, 8, 9, 10, 61, 62, 63, 64, 127, 128, 250, 4095, 4096] {
                if !fd && len >= 4096 {
                    continue;
                }
                let mut config = if fd {
                    IsoTpConfig::config_init_can_fd()
                } else {
                    IsoTpConfig::default()
                };
                if !padded {
                    config.tx_frame_size = None;
                }
                config.rx_desired_block_size = Some(3);
                config.rx_desired_separation = Some(Duration::from_ticks(100));
                let mut tx = IsoTpTransport::<5000, 1>::new(config).unwrap();
                let mut rx = IsoTpTransport::<1, 5000>::new(config).unwrap();
                let payload: Vec<u8> = (0..len).map(|i| i as u8).collect();
                tx.write(&payload).unwrap();
                for tick in 0..20000 {
                    let now = at(tick * 100);
                    if let Some(p) = tx.packet_tx(now) {
                        assert!(Dlc::new(p.packet.data().len() as u8).is_some());
                        tx.packet_tx_done(p.token, now).unwrap();
                        rx.packet_rx(p.packet, now).unwrap();
                    }
                    if let Some(p) = rx.packet_tx(now) {
                        rx.packet_tx_done(p.token, now).unwrap();
                        tx.packet_rx(p.packet, now).unwrap();
                    }
                    if let Some(received) = rx.received() {
                        assert_eq!(
                            received,
                            payload.as_slice(),
                            "fd={fd} padded={padded} len={len}"
                        );
                        assert!(matches!(tx.tx_status(), TxStatus::Complete(_)));
                        break;
                    }
                }
                assert!(rx.received().is_some(), "fd={fd} padded={padded} len={len}");
            }
        }
    }
}
