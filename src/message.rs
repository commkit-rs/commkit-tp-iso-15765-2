/// Reusable ISO-TP message storage, owned or borrowed by the transport.
pub type IsoTpMessage<const N: usize> = commkit::Bytes<N>;
