use crate::{BufferedIsoTpTransport, CanMode, IsoTpConfig, IsoTpError, IsoTpEvents};
use commkit::{
    Instant, LinkControl, MessageBuffer, MessageChannel, Received, Transport, TransportChannel,
    TransportChannelError, TxToken,
};
use commkit_link_can::{CanError, CanId, TrackedCan};

/// A polled, normally addressed ISO-TP connection on a dedicated CAN link.
/// Frames outside this connection are discarded.
pub struct IsoTpChannel<L, TX: MessageBuffer, RX: MessageBuffer> {
    link: L,
    transport: BufferedIsoTpTransport<TX, RX>,
    rx_id: CanId,
    pending: Option<TxToken>,
}

impl<L: TrackedCan, TX: MessageBuffer, RX: MessageBuffer> IsoTpChannel<L, TX, RX> {
    pub fn new(
        link: L,
        tx: TX,
        rx: RX,
        rx_id: CanId,
        config: IsoTpConfig,
    ) -> Result<Self, IsoTpError> {
        if !rx_id.is_valid() {
            return Err(IsoTpError::InvalidConfig);
        }
        Ok(Self {
            link,
            transport: BufferedIsoTpTransport::with_buffers(config, tx, rx)?,
            rx_id,
            pending: None,
        })
    }

    pub fn take_events(&mut self) -> IsoTpEvents {
        self.transport.take_events()
    }

    pub fn tx_idle(&self) -> bool {
        self.pending.is_none() && !self.transport.busy()
    }

    pub fn is_idle(&self) -> bool {
        self.tx_idle() && self.transport.received().is_none()
    }

    pub fn idle_link(&mut self) -> Option<&mut L> {
        self.is_idle().then_some(&mut self.link)
    }

    fn cancel_stale(&mut self) {
        if self.pending.is_some() && self.pending != self.transport.prepared_token() {
            self.link.abort_tracked();
            self.pending = None;
        }
    }

    pub fn poll(&mut self, now: Instant) {
        self.transport.poll(now);
        self.cancel_stale();
        if let Some(token) = self.pending {
            match self.link.poll_tx() {
                Ok(false) => {}
                Ok(true) => {
                    self.pending = None;
                    let _ = self.transport.packet_tx_done(token, now);
                    // Give the session a chance to switch profiles before the next request.
                    if self.tx_idle() {
                        return;
                    }
                }
                Err(_) => {
                    self.pending = None;
                    let _ = self
                        .transport
                        .packet_tx_failed(token, IsoTpError::LinkFailure);
                    return;
                }
            }
        }

        let fd = matches!(self.transport.config().can_mode, CanMode::Fd { .. });
        for _ in 0..16 {
            match self.link.recv() {
                Ok(Some(frame)) if frame.id == self.rx_id && !frame.rtr && frame.fd == fd => {
                    let _ = self.transport.packet_rx(frame, now);
                    break;
                }
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(_) => {
                    self.transport.abort(IsoTpError::LinkFailure);
                    break;
                }
            }
        }

        // A new SF/FF may have replaced a pending data or flow-control frame.
        self.cancel_stale();
        if self.pending.is_none()
            && let Some(output) = self.transport.packet_tx(now)
        {
            match self.link.send_tracked(&output.packet) {
                Ok(()) => self.pending = Some(output.token),
                Err(CanError::TxBusy) => {}
                Err(_) => {
                    let _ = self
                        .transport
                        .packet_tx_failed(output.token, IsoTpError::LinkFailure);
                }
            }
        }
    }
}

impl<L: TrackedCan, TX: MessageBuffer, RX: MessageBuffer> MessageChannel
    for IsoTpChannel<L, TX, RX>
{
    type RxMetadata = ();
    type TxMetadata = ();
    type Error = TransportChannelError<IsoTpError>;

    fn link_control(&mut self) -> Option<&mut dyn LinkControl> {
        self.tx_idle().then_some(&mut self.link)?.link_control()
    }

    fn poll_receive(&mut self, buffer: &mut [u8]) -> Result<Option<Received<()>>, Self::Error> {
        let mut channel = TransportChannel::new(&mut self.transport);
        let result = channel.poll_receive(buffer);
        if matches!(result, Err(TransportChannelError::MessageTooLong)) {
            channel.discard_received();
        }
        result
    }

    fn send(&mut self, _: &(), bytes: &[u8]) -> Result<(), Self::Error> {
        TransportChannel::new(&mut self.transport).send(&(), bytes)
    }

    fn poll_transmit(&mut self, now: Instant) -> Result<Option<Instant>, Self::Error> {
        TransportChannel::new(&mut self.transport).poll_transmit(now)
    }
}
