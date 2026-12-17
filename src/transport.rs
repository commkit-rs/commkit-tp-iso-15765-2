use crate::pci::{self, FlowStatus, Pci};
use crate::{CanMode, IsoTpConfig, IsoTpError, IsoTpState};
use commkit::{
    Bytes, Duration, Instant, MessageBuffer, PendingPacket, Transport, TxStatus, TxToken,
};
use commkit_link_can::{CanFrame, MAX_DATA_LEN};

/// Allocation-free convenience type. Use BufferedIsoTpTransport::with_buffers to
/// borrow independently allocated (including static) TX and RX messages.
pub type IsoTpTransport<const TX: usize, const RX: usize> =
    BufferedIsoTpTransport<Bytes<TX>, Bytes<RX>>;

/// Sticky notifications, drained explicitly with take_events.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct IsoTpEvents {
    pub rx_replaced: bool,
    pub tx_aborted: bool,
    pub rx_overflow: bool,
    /// More than one unconsumed error occurred; take_error retains the first.
    pub errors_lost: bool,
}

#[derive(Clone, Copy)]
enum PacketKind {
    Single,
    First,
    Consecutive,
    Control(FlowStatus),
}
#[derive(Clone, Copy)]
struct Prepared {
    output: PendingPacket<CanFrame>,
    kind: PacketKind,
    count: usize,
    deadline: Instant,
}

/// Single logical connection. Valid SF/FF replaces existing work, notifying the
/// caller. TX/RX storage is retained in place; no second full-message RX allocation.
pub struct BufferedIsoTpTransport<TX: MessageBuffer, RX: MessageBuffer> {
    config: IsoTpConfig,
    tx: TX,
    rx: RX,
    state: IsoTpState,
    tx_status: TxStatus<IsoTpError>,
    tx_sent: usize,
    tx_seq: u8,
    tx_block: Option<u8>,
    tx_st_min: Duration,
    tx_waits: u8,
    next_tx_at: Option<Instant>,
    rx_total: usize,
    rx_seq: u8,
    rx_block: Option<u8>,
    rx_dl: usize,
    rx_ready: bool,
    rx_waiting_fc: bool,
    control: Option<FlowStatus>,
    prepared: Option<Prepared>,
    next_token: u64,
    protocol_deadline: Option<Instant>,
    error: Option<IsoTpError>,
    events: IsoTpEvents,
}

impl<const TX: usize, const RX: usize> BufferedIsoTpTransport<Bytes<TX>, Bytes<RX>> {
    pub fn new(config: IsoTpConfig) -> Result<Self, IsoTpError> {
        Self::with_buffers(config, Bytes::empty(), Bytes::empty())
    }
}
impl<const TX: usize, const RX: usize> Default for BufferedIsoTpTransport<Bytes<TX>, Bytes<RX>> {
    fn default() -> Self {
        Self::new(IsoTpConfig::default()).expect("valid default ISO-TP configuration")
    }
}

impl<TX: MessageBuffer, RX: MessageBuffer> BufferedIsoTpTransport<TX, RX> {
    /// Takes ownership of storage or mutable references to static messages. Clears
    /// their initial lengths. The borrow lasts until release returns the buffers.
    pub fn with_buffers(config: IsoTpConfig, mut tx: TX, mut rx: RX) -> Result<Self, IsoTpError> {
        config.validate()?;
        tx.clear();
        rx.clear();
        Ok(Self {
            config,
            tx,
            rx,
            state: IsoTpState::Idle,
            tx_status: TxStatus::Idle,
            tx_sent: 0,
            tx_seq: 1,
            tx_block: None,
            tx_st_min: Duration::from_ticks(0),
            tx_waits: 0,
            next_tx_at: None,
            rx_total: 0,
            rx_seq: 1,
            rx_block: None,
            rx_dl: 0,
            rx_ready: false,
            rx_waiting_fc: false,
            control: None,
            prepared: None,
            next_token: 0,
            protocol_deadline: None,
            error: None,
            events: IsoTpEvents::default(),
        })
    }
    pub fn config(&self) -> &IsoTpConfig {
        &self.config
    }
    pub fn release(self) -> (TX, RX) {
        (self.tx, self.rx)
    }
    pub fn take_events(&mut self) -> IsoTpEvents {
        core::mem::take(&mut self.events)
    }
    pub fn tx_progress(&self) -> (usize, usize) {
        (self.tx_sent, self.tx.len())
    }
    pub fn rx_progress(&self) -> (usize, usize) {
        (self.rx.len(), self.rx_total)
    }
    pub fn rx_capacity(&self) -> usize {
        self.rx.capacity()
    }
    pub fn packet_tx_separation(&self) -> Duration {
        self.tx_st_min
    }

    pub(crate) fn prepared_token(&self) -> Option<TxToken> {
        self.prepared.map(|p| p.output.token)
    }

    pub(crate) fn busy(&self) -> bool {
        matches!(self.tx_status, TxStatus::Pending)
            || self.state == IsoTpState::Receiving
            || self.prepared.is_some()
            || self.control.is_some()
    }
    /// Encode directly into the transport's static TX message, then call start_tx.
    pub fn tx_message_mut(&mut self) -> Result<&mut TX, IsoTpError> {
        if self.busy() {
            Err(IsoTpError::Busy)
        } else {
            Ok(&mut self.tx)
        }
    }
    pub fn start_tx(&mut self) -> Result<(), IsoTpError> {
        if self.busy() {
            return Err(IsoTpError::Busy);
        }
        self.check_tx_len(self.tx.len())?;
        // A new accepted transfer acknowledges the preceding TX failure. Keep
        // unrelated RX errors observable through take_error.
        if let TxStatus::Failed(error) = self.tx_status
            && self.error == Some(error)
        {
            self.error = None;
        }
        self.tx_sent = 0;
        self.tx_seq = 1;
        self.tx_block = None;
        self.tx_st_min = Duration::from_ticks(0);
        self.tx_waits = 0;
        self.next_tx_at = None;
        self.protocol_deadline = None;
        self.tx_status = TxStatus::Pending;
        self.state = IsoTpState::Transmitting;
        Ok(())
    }
    fn check_tx_len(&self, len: usize) -> Result<(), IsoTpError> {
        if len == 0 {
            return Err(IsoTpError::EmptyMessage);
        }
        if len > self.tx.capacity() || len > u32::MAX as usize {
            return Err(IsoTpError::MessageTooLarge);
        }
        pci::use_escaped_first(self.config.tx_pci_format, len).map(|_| ())
    }
    /// Cancel live work. Tokens are never reused by reset, so late completions fail.
    pub fn reset(&mut self) {
        self.replace_work();
        self.tx.clear();
        self.rx.clear();
    }
    fn replace_work(&mut self) {
        if matches!(self.tx_status, TxStatus::Pending) {
            self.tx_status = TxStatus::Failed(IsoTpError::Replaced);
            self.events.tx_aborted = true;
        }
        if self.rx_ready || self.state == IsoTpState::Receiving {
            self.events.rx_replaced = true;
        }
        self.tx_sent = 0;
        self.rx.clear();
        self.rx_total = 0;
        self.rx_ready = false;
        self.rx_waiting_fc = false;
        self.control = None;
        self.prepared = None;
        self.protocol_deadline = None;
        self.next_tx_at = None;
        self.state = IsoTpState::Idle;
    }
    fn record_error(&mut self, error: IsoTpError) {
        if self.error.is_none() {
            self.error = Some(error);
        } else {
            self.events.errors_lost = true;
        }
    }
    pub(crate) fn abort(&mut self, error: IsoTpError) {
        if matches!(self.tx_status, TxStatus::Pending) {
            self.tx_status = TxStatus::Failed(error);
            self.events.tx_aborted = true;
        }
        self.prepared = None;
        self.control = None;
        self.protocol_deadline = None;
        self.next_tx_at = None;
        self.rx_waiting_fc = false;
        self.state = if self.rx_ready {
            IsoTpState::Received
        } else {
            IsoTpState::Idle
        };
        self.record_error(error);
    }
    fn frame_cap(&self) -> usize {
        self.config
            .tx_frame_size
            .map(|d| d.len())
            .unwrap_or(match self.config.can_mode {
                CanMode::Classic => 8,
                CanMode::Fd { .. } => 64,
            })
    }
    fn finish_frame(&self, buf: &mut [u8; MAX_DATA_LEN], len: usize) -> CanFrame {
        let target = self.config.tx_frame_size.map(|d| d.len()).unwrap_or(len);
        let final_len = commkit_link_can::Dlc::round_up(target)
            .expect("validated CAN frame length")
            .len();
        buf[len..final_len].fill(self.config.padding_byte);
        let (fd, brs) = match self.config.can_mode {
            CanMode::Classic => (false, false),
            CanMode::Fd { brs } => (true, brs),
        };
        CanFrame::new(self.config.tx_id, fd, brs, false, &buf[..final_len])
            .expect("validated frame configuration")
    }
    fn queue_fc(&mut self, status: FlowStatus) {
        self.control = Some(status);
        self.rx_waiting_fc = true;
        self.protocol_deadline = None;
        self.rx_block = self.config.rx_desired_block_size.filter(|&n| n != 0);
    }
    fn complete_rx(&mut self) {
        self.rx_ready = true;
        self.state = IsoTpState::Received;
        self.protocol_deadline = None;
        self.rx_waiting_fc = false;
    }
    fn receive(&mut self, frame: CanFrame, now: Instant) -> Result<(), IsoTpError> {
        frame.validate().map_err(|_| IsoTpError::PciInvalid)?;
        if frame.rtr {
            return Err(IsoTpError::PciInvalid);
        }
        let data = frame.data();
        let parsed = pci::parse(data, self.config.rx_pci_format)?;
        match parsed {
            Pci::SingleFrame { header_len, len } => {
                if len == 0
                    || header_len + len > data.len()
                    || (data.len() > 8) != (header_len == 2)
                {
                    return Err(IsoTpError::PciInvalid);
                }
                self.replace_work();
                if len > self.rx.capacity() {
                    self.events.rx_overflow = true;
                    return Err(IsoTpError::MessageTooLarge);
                }
                self.rx
                    .replace(&data[header_len..header_len + len])
                    .map_err(|_| IsoTpError::MessageTooLarge)?;
                self.rx_total = len;
                self.complete_rx();
            }
            Pci::FirstFrame {
                header_len,
                total_len,
            } => {
                let sf_capacity = if data.len() > 8 { data.len() - 2 } else { 7 };
                if data.len() < 8
                    || total_len <= sf_capacity
                    || header_len >= data.len()
                    || (header_len == 6 && total_len < 4096)
                {
                    return Err(IsoTpError::PciInvalid);
                }
                self.replace_work();
                if total_len > self.rx.capacity() {
                    self.events.rx_overflow = true;
                    self.queue_fc(FlowStatus::Overflow);
                    return Err(IsoTpError::MessageTooLarge);
                }
                self.rx
                    .replace(&data[header_len..])
                    .map_err(|_| IsoTpError::MessageTooLarge)?;
                self.rx_total = total_len;
                self.rx_seq = 1;
                self.rx_dl = data.len();
                self.state = IsoTpState::Receiving;
                self.queue_fc(FlowStatus::ContinueToSend);
            }
            Pci::ConsecutiveFrame { seq } => {
                if self.state != IsoTpState::Receiving || self.rx_waiting_fc {
                    return Err(IsoTpError::UnexpPdu);
                }
                if seq != self.rx_seq {
                    self.abort(IsoTpError::WrongSn);
                    return Err(IsoTpError::WrongSn);
                }
                let remaining = self.rx_total - self.rx.len();
                if data.len() < 2
                    || data.len() > self.rx_dl
                    || (remaining > data.len() - 1 && data.len() != self.rx_dl)
                {
                    self.abort(IsoTpError::PciInvalid);
                    return Err(IsoTpError::PciInvalid);
                }
                let count = remaining.min(data.len() - 1);
                let start = self.rx.len();
                self.rx.storage_mut()[start..start + count].copy_from_slice(&data[1..1 + count]);
                self.rx
                    .set_len(start + count)
                    .map_err(|_| IsoTpError::MessageTooLarge)?;
                self.rx_seq = pci::next_seq(seq);
                if self.rx.len() == self.rx_total {
                    self.complete_rx();
                } else {
                    self.protocol_deadline = Some(now + self.config.n_cr_timeout);
                    if let Some(block) = self.rx_block.as_mut() {
                        *block -= 1;
                        if *block == 0 {
                            self.queue_fc(FlowStatus::ContinueToSend);
                        }
                    }
                }
            }
            Pci::FlowControl {
                status,
                block_size,
                st_min,
            } => {
                if self.state != IsoTpState::AwaitingFlowControl {
                    return Err(IsoTpError::UnexpPdu);
                }
                match status {
                    FlowStatus::ContinueToSend => {
                        self.tx_waits = 0;
                        self.tx_block = (block_size != 0).then_some(block_size);
                        self.tx_st_min = pci::st_min_to_duration(st_min);
                        self.protocol_deadline = None;
                        self.state = IsoTpState::Transmitting;
                        // Conservatively pace the first CF after FC as well.
                        self.next_tx_at = Some(now + self.tx_st_min);
                    }
                    FlowStatus::Wait => {
                        if self.tx_waits >= self.config.wft_max {
                            self.abort(IsoTpError::WftOvrn);
                            return Err(IsoTpError::WftOvrn);
                        }
                        self.tx_waits += 1;
                        self.protocol_deadline = Some(now + self.config.n_bs_timeout);
                    }
                    FlowStatus::Overflow => {
                        self.abort(IsoTpError::BufferOvflw);
                        return Err(IsoTpError::BufferOvflw);
                    }
                }
            }
        }
        Ok(())
    }
}
impl<TX: MessageBuffer, RX: MessageBuffer> Transport for BufferedIsoTpTransport<TX, RX> {
    type Packet = CanFrame;
    type Error = IsoTpError;
    type State = IsoTpState;
    fn packet_rx(&mut self, packet: CanFrame, now: Instant) -> Result<(), IsoTpError> {
        self.poll(now);
        let result = self.receive(packet, now);
        if let Err(error) = result {
            if error == IsoTpError::InvalidFs && self.state == IsoTpState::AwaitingFlowControl {
                self.abort(error);
            } else if self.error != Some(error) {
                self.record_error(error);
            }
        }
        result
    }
    fn packet_tx(&mut self, now: Instant) -> Option<PendingPacket<CanFrame>> {
        self.poll(now);
        if let Some(p) = self.prepared {
            return Some(p.output);
        }
        let mut buf = [0; MAX_DATA_LEN];
        let (kind, count, len) = if let Some(status) = self.control {
            let len = pci::encode_flow_control(
                &mut buf,
                status,
                self.config.rx_desired_block_size.unwrap_or(0),
                self.config
                    .rx_desired_separation
                    .map(pci::duration_to_st_min)
                    .unwrap_or(0),
            );
            (PacketKind::Control(status), 0, len)
        } else {
            if self.state != IsoTpState::Transmitting || self.next_tx_at.is_some_and(|at| now < at)
            {
                return None;
            }
            let cap = self.frame_cap();
            if self.tx_sent == 0 {
                let escaped =
                    self.config.tx_frame_size.is_some_and(|d| d.len() > 8) || self.tx.len() > 7;
                let hdr = if escaped { 2 } else { 1 };
                if self.tx.len() + hdr <= cap {
                    pci::encode_single_header(&mut buf, self.tx.len(), escaped);
                    buf[hdr..hdr + self.tx.len()].copy_from_slice(self.tx.as_bytes());
                    (PacketKind::Single, self.tx.len(), hdr + self.tx.len())
                } else {
                    let escaped = self.tx.len() >= 4096;
                    let hdr = pci::encode_first_header(&mut buf, self.tx.len(), escaped);
                    let count = cap - hdr;
                    buf[hdr..hdr + count].copy_from_slice(&self.tx.as_bytes()[..count]);
                    (PacketKind::First, count, hdr + count)
                }
            } else {
                let hdr = pci::encode_consecutive_header(&mut buf, self.tx_seq);
                let count = (cap - hdr).min(self.tx.len() - self.tx_sent);
                buf[hdr..hdr + count]
                    .copy_from_slice(&self.tx.as_bytes()[self.tx_sent..self.tx_sent + count]);
                (PacketKind::Consecutive, count, hdr + count)
            }
        };
        let output = PendingPacket {
            token: TxToken(self.next_token),
            packet: self.finish_frame(&mut buf, len),
        };
        self.next_token = self.next_token.wrapping_add(1);
        self.prepared = Some(Prepared {
            output,
            kind,
            count,
            deadline: now + self.config.n_a_timeout,
        });
        Some(output)
    }
    fn packet_tx_done(&mut self, token: TxToken, now: Instant) -> Result<(), IsoTpError> {
        self.poll(now);
        let p = self
            .prepared
            .filter(|p| p.output.token == token)
            .ok_or(IsoTpError::UnexpectedCompletion)?;
        self.prepared = None;
        match p.kind {
            PacketKind::Control(status) => {
                self.control = None;
                self.rx_waiting_fc = false;
                if matches!(status, FlowStatus::ContinueToSend) {
                    self.protocol_deadline = Some(now + self.config.n_cr_timeout);
                }
            }
            PacketKind::First => {
                self.tx_sent += p.count;
                self.state = IsoTpState::AwaitingFlowControl;
                self.protocol_deadline = Some(now + self.config.n_bs_timeout);
            }
            PacketKind::Single | PacketKind::Consecutive => {
                self.tx_sent += p.count;
                if self.tx_sent == self.tx.len() {
                    self.tx_status = TxStatus::Complete(now);
                    self.state = if self.rx_ready {
                        IsoTpState::Received
                    } else {
                        IsoTpState::Idle
                    };
                    self.next_tx_at = None;
                    self.protocol_deadline = None;
                } else {
                    self.tx_seq = pci::next_seq(self.tx_seq);
                    self.next_tx_at = Some(now + self.tx_st_min);
                    if let Some(block) = self.tx_block.as_mut() {
                        *block -= 1;
                        if *block == 0 {
                            self.state = IsoTpState::AwaitingFlowControl;
                            self.next_tx_at = None;
                            self.protocol_deadline = Some(now + self.config.n_bs_timeout);
                        }
                    }
                }
            }
        }
        Ok(())
    }
    fn packet_tx_failed(&mut self, token: TxToken, error: IsoTpError) -> Result<(), IsoTpError> {
        if !self.prepared.is_some_and(|p| p.output.token == token) {
            return Err(IsoTpError::UnexpectedCompletion);
        }
        self.abort(error);
        Ok(())
    }
    fn write(&mut self, payload: &[u8]) -> Result<(), IsoTpError> {
        if self.busy() {
            return Err(IsoTpError::Busy);
        }
        self.check_tx_len(payload.len())?;
        self.tx
            .replace(payload)
            .map_err(|_| IsoTpError::MessageTooLarge)?;
        self.start_tx()
    }
    fn tx_capacity(&self) -> usize {
        self.tx.capacity()
    }
    fn tx_status(&self) -> TxStatus<IsoTpError> {
        self.tx_status
    }
    fn received(&self) -> Option<&[u8]> {
        self.rx_ready.then(|| self.rx.as_bytes())
    }
    fn release_received(&mut self) {
        self.rx_ready = false;
        if self.state == IsoTpState::Received {
            self.state = IsoTpState::Idle;
        }
    }
    fn take_error(&mut self) -> Option<IsoTpError> {
        self.error.take()
    }
    fn poll(&mut self, now: Instant) -> IsoTpState {
        if self.prepared.is_some_and(|p| now >= p.deadline) {
            self.abort(IsoTpError::TimeoutA);
        } else if self.protocol_deadline.is_some_and(|at| now >= at) {
            let error = if self.state == IsoTpState::AwaitingFlowControl {
                IsoTpError::TimeoutBs
            } else {
                IsoTpError::TimeoutCr
            };
            self.abort(error);
        }
        self.state
    }
    fn next_deadline(&self) -> Option<Instant> {
        [
            self.prepared.map(|p| p.deadline),
            self.protocol_deadline,
            if self.prepared.is_none() {
                self.next_tx_at
            } else {
                None
            },
        ]
        .into_iter()
        .flatten()
        .min()
    }
}
