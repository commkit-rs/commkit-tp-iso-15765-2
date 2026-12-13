# commkit-tp-iso-15765-2

This crate implements ISO-TP over Classic CAN and CAN FD for [commkit](https://github.com/commkit-rs/commkit). `IsoTpChannel` splits outgoing messages across CAN frames, reassembles incoming frames, and handles flow control between the two endpoints.
