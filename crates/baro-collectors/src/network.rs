use baro_core::network::{Direction, InterfaceInterval};

use crate::parsers::NetIfaceRaw;

pub(crate) fn intervals(
    current: &NetIfaceRaw,
    previous: &NetIfaceRaw,
) -> impl Iterator<Item = InterfaceInterval> {
    [
        (
            Direction::Receive,
            current.recv_packets.zip(previous.recv_packets),
            (current.recv_drops, previous.recv_drops),
            (current.recv_errs, previous.recv_errs),
        ),
        (
            Direction::Transmit,
            current.send_packets.zip(previous.send_packets),
            (current.send_drops, previous.send_drops),
            (current.send_errs, previous.send_errs),
        ),
    ]
    .into_iter()
    .filter_map(move |(direction, packets, drops, errors)| {
        Some(InterfaceInterval {
            interface: current.name.clone(),
            kind: current.kind,
            direction,
            packets: packets.and_then(|(now, then)| now.checked_sub(then))?,
            drops: drops.0.checked_sub(drops.1)?,
            errors: errors.0.checked_sub(errors.1)?,
        })
    })
}
