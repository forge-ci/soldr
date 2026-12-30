//! Advisory ownership inside one sequential window. The trusted supervisors
//! agree on complementary sides before startup. No lease or trust follows
//! from a side, and the same authenticated stream protocol serves both.
use super::*;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PairSide {
    Even,
    Odd,
}

impl PairSide {
    pub(super) fn owns(self, index: u32) -> bool {
        index.is_multiple_of(2) == matches!(self, Self::Even)
    }
}

impl Plan {
    pub(super) fn side(&self) -> Option<PairSide> {
        let seed = self.seed.as_ref()?;
        let (&ip, locality) = self.allowed.first_key_value()?;
        if self.origin.is_some()
            && self.token_file.is_some()
            && self.allowed.len() == 1
            && ip != seed.ip
            && (5..=90).contains(&seed.seconds)
            && (262144..=125_000_000).contains(&seed.bytes_per_second)
            && matches!(locality, Locality::Lan | Locality::Zone)
            && self
                .block
                .attestations
                .iter()
                .any(|a| a.public_key_hex == seed.signer_hex)
        {
            self.pair_side
        } else {
            None
        }
    }
}

impl<'a> Sequential<'a> {
    pub(super) fn owned(&self, side: PairSide) -> Option<&'a ChunkRef> {
        let first = self.next()?.index;
        let start = self.active.first().map_or(first, |i| first.min(*i));
        self.missing
            .range(..start.saturating_add(8))
            .find_map(|(&i, &piece)| side.owns(i).then_some(piece))
    }

    pub(super) fn assign(
        &self,
        lanes: &[Lane],
        unavailable: &HashSet<(usize, u32)>,
        discovering: bool,
    ) -> Option<(usize, &'a ChunkRef)> {
        let first = self.next()?;
        if let Some(side) = self.side {
            let origin = lanes
                .iter()
                .position(|l| !l.failed && l.locality == Locality::Origin);
            let mut peers = lanes.iter().enumerate().filter(|(i, l)| {
                !l.failed
                    && matches!(l.locality, Locality::Lan | Locality::Zone)
                    && !unavailable.contains(&(*i, first.index))
            });
            if let Some(i) = origin {
                let peer = peers.next();
                if let Some((j, _)) = peer.filter(|(_, l)| !l.busy && !side.owns(first.index)) {
                    return Some((j, first));
                }
                if peer.is_some() || discovering {
                    if lanes[i].busy {
                        return None;
                    }
                    if let Some(piece) = self.owned(side) {
                        return Some((i, piece));
                    }
                    // Never idle an entire reader waiting for a missing peer.
                    if peer.is_some() && !self.active.is_empty() {
                        return None;
                    }
                }
            }
        }
        lanes
            .iter()
            .enumerate()
            .filter(|(i, l)| !l.failed && !l.busy && !unavailable.contains(&(*i, first.index)))
            .min_by_key(|(_, l)| l.locality.cost(l.ms))
            .map(|(i, _)| (i, first))
    }
}

impl Source {
    pub(super) async fn read_available(
        &self,
        piece: &ChunkRef,
        stride: usize,
        paired_peer: bool,
    ) -> io::Result<Vec<u8>> {
        // An authenticated empty FIN means the remote spool may still be
        // filling this piece. All retries share the original request deadline.
        if paired_peer {
            for ms in [5, 15, 35, 70] {
                let data = self.read(piece, stride).await?;
                if !data.is_empty() {
                    return Ok(data);
                }
                tokio::time::sleep(Duration::from_millis(ms)).await;
            }
        }
        self.read(piece, stride).await
    }
}

impl Report {
    pub(super) fn record_piece(
        &mut self,
        locality: Locality,
        side: Option<PairSide>,
        piece: &ChunkRef,
    ) {
        if locality != Locality::Origin {
            self.peer_bytes += piece.wire_len;
            return;
        }
        self.origin_bytes += piece.wire_len;
        if let Some(side) = side {
            if side.owns(piece.index) {
                self.paired_origin_pieces += 1;
            } else {
                self.paired_rescues += 1;
            }
        }
    }
}
