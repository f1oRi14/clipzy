//! Which surfaces of the graphics card are free and which ones are in use.

/// What is happening with a surface. It becomes free only when its output came out and
/// the encoder released the image, which AMD encoders do later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuSurfaceSlotState {
    Free,
    Converting,
    ReadyForMft {
        timestamp_100ns: i64,
    },
    SubmittedToMft {
        timestamp_100ns: i64,
    },
    /// The output came out, but the encoder still holds the image.
    HeldByMft {
        timestamp_100ns: i64,
    },
    Quarantined,
}

/// Knows which surfaces are in use. The textures belong to the capture.
#[derive(Debug)]
pub struct GpuNv12PoolLedger {
    pub(super) states: Vec<GpuSurfaceSlotState>,
    acquisition_counts: Vec<u64>,
    reuse_counts: Vec<u64>,
    high_watermark: usize,
    released_count: u64,
    next_acquisition_index: usize,
    /// Frames replaced while they waited; the encoder worker skips them when
    /// their command reaches it.
    pub(super) replaced: Vec<(usize, i64)>,
    last_submitted_timestamp_100ns: Option<i64>,
}

/// A waiting frame gave up its slot to a newer one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuSurfaceReplacement {
    pub slot: usize,
    /// Time left without a frame in the clip where the replaced one was.
    pub remaining_gap_100ns: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuNv12PoolSnapshot {
    pub capacity: usize,
    pub free_slots: usize,
    pub busy_slots: usize,
    pub quarantined_slots: usize,
    pub high_watermark: usize,
    pub acquisition_counts: Vec<u64>,
    pub reuse_counts: Vec<u64>,
    pub released_count: u64,
}

impl GpuNv12PoolLedger {
    pub fn new(capacity: usize) -> Result<Self, String> {
        if capacity == 0 {
            return Err("GPU surface pool capacity must be greater than zero".to_owned());
        }
        Ok(Self {
            states: vec![GpuSurfaceSlotState::Free; capacity],
            acquisition_counts: vec![0; capacity],
            reuse_counts: vec![0; capacity],
            high_watermark: 0,
            released_count: 0,
            next_acquisition_index: 0,
            replaced: Vec::new(),
            last_submitted_timestamp_100ns: None,
        })
    }

    /// Never waits: `None` means that every surface is in use.
    pub fn try_acquire(&mut self) -> Option<usize> {
        // Take turns, so that all of them are used.
        let capacity = self.states.len();
        let index = (0..capacity)
            .map(|offset| (self.next_acquisition_index + offset) % capacity)
            .find(|&candidate| self.states[candidate] == GpuSurfaceSlotState::Free)?;
        self.next_acquisition_index = (index + 1) % capacity;
        if self.acquisition_counts[index] > 0 {
            self.reuse_counts[index] = self.reuse_counts[index].saturating_add(1);
        }
        self.acquisition_counts[index] = self.acquisition_counts[index].saturating_add(1);
        self.states[index] = GpuSurfaceSlotState::Converting;
        self.high_watermark = self.high_watermark.max(self.busy_slot_count());
        Some(index)
    }

    /// Makes room for the frame at `timestamp_100ns` when every slot is busy.
    ///
    /// Discarding each new frame until the encoder recovers leaves one long
    /// pause in the clip. This replaces instead the waiting frame whose absence
    /// is least visible: the one with the closest neighbours. The same number of
    /// frames is lost, spread over the whole wait. `None` means that discarding
    /// the new frame leaves the smaller gap, or that nothing can be replaced.
    ///
    /// The returned slot is `Converting`, exactly as after `try_acquire`.
    pub fn try_replace_waiting(&mut self, timestamp_100ns: i64) -> Option<GpuSurfaceReplacement> {
        let mut waiting: Vec<(i64, usize)> = self
            .states
            .iter()
            .enumerate()
            .filter_map(|(slot, state)| match *state {
                GpuSurfaceSlotState::ReadyForMft { timestamp_100ns } => {
                    Some((timestamp_100ns, slot))
                }
                _ => None,
            })
            .collect();
        waiting.sort_unstable();
        let newest_waiting = waiting.last()?.0;
        // If the new frame is discarded, the next one arrives about one more
        // interval later.
        let gap_without_new_frame = timestamp_100ns
            .saturating_sub(newest_waiting)
            .saturating_mul(2);

        let (remaining_gap_100ns, index) = (0..waiting.len())
            .filter_map(|index| {
                // The first frame of the session anchors the timeline.
                let before = match index.checked_sub(1) {
                    Some(previous) => waiting[previous].0,
                    None => self.last_submitted_timestamp_100ns?,
                };
                let after = waiting
                    .get(index + 1)
                    .map_or(timestamp_100ns, |next| next.0);
                Some((after.saturating_sub(before), index))
            })
            .min()?;
        if remaining_gap_100ns >= gap_without_new_frame {
            return None;
        }

        let (replaced_timestamp, slot) = waiting[index];
        self.replaced.push((slot, replaced_timestamp));
        self.states[slot] = GpuSurfaceSlotState::Converting;
        Some(GpuSurfaceReplacement {
            slot,
            remaining_gap_100ns,
        })
    }

    /// Called by the encoder worker when it takes a frame from its queue.
    /// `Ok(false)` means the frame was replaced and must be skipped. After
    /// `Ok(true)` the frame can no longer be replaced.
    pub fn claim_for_encoder(&mut self, slot: usize, timestamp_100ns: i64) -> Result<bool, String> {
        if let Some(index) = self
            .replaced
            .iter()
            .position(|frame| *frame == (slot, timestamp_100ns))
        {
            self.replaced.swap_remove(index);
            return Ok(false);
        }
        self.mark_submitted(slot, timestamp_100ns)?;
        Ok(true)
    }

    pub fn mark_ready(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        if *state != GpuSurfaceSlotState::Converting {
            return Err(format!(
                "GPU surface slot {slot} cannot become ready from state {state:?}"
            ));
        }
        *state = GpuSurfaceSlotState::ReadyForMft { timestamp_100ns };
        Ok(())
    }

    pub fn mark_submitted(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        match *state {
            GpuSurfaceSlotState::ReadyForMft {
                timestamp_100ns: ready_timestamp,
            } if ready_timestamp == timestamp_100ns => {
                *state = GpuSurfaceSlotState::SubmittedToMft { timestamp_100ns };
                self.last_submitted_timestamp_100ns = Some(timestamp_100ns);
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot be submitted for PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// Frees a surface that did not fit in the queue. The encoder never saw it.
    pub fn cancel_ready_submission(
        &mut self,
        slot: usize,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        match *state {
            GpuSurfaceSlotState::ReadyForMft {
                timestamp_100ns: ready_timestamp,
            } if ready_timestamp == timestamp_100ns => {
                *state = GpuSurfaceSlotState::Free;
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot cancel ready PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// Frees the surface whose output came out.
    pub fn release_matched_output(
        &mut self,
        slot: usize,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        let state = self
            .states
            .get(slot)
            .copied()
            .ok_or_else(|| format!("GPU surface pool slot index {slot} is out of range"))?;
        match state {
            GpuSurfaceSlotState::SubmittedToMft {
                timestamp_100ns: submitted_timestamp,
            } if submitted_timestamp == timestamp_100ns => {
                self.states[slot] = GpuSurfaceSlotState::Free;
                self.released_count += 1;
                Ok(())
            }
            other => Err(format!(
                "GPU surface slot {slot} cannot be released by output PTS {timestamp_100ns}; current state is {other:?}"
            )),
        }
    }

    /// The output of this slot is complete, but the encoder may still hold its
    /// input sample; `release_held_sample` frees the slot.
    pub fn hold_matched_output(&mut self, slot: usize, timestamp_100ns: i64) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        if *state != (GpuSurfaceSlotState::SubmittedToMft { timestamp_100ns }) {
            return Err(format!(
                "GPU surface slot {slot} cannot wait for its sample at PTS {timestamp_100ns}; current state is {state:?}"
            ));
        }
        *state = GpuSurfaceSlotState::HeldByMft { timestamp_100ns };
        Ok(())
    }

    /// Nothing uses the input sample of this slot any more. Ignored after a
    /// failure, when the slot is already quarantined.
    pub fn release_held_sample(&mut self, slot: usize, timestamp_100ns: i64) {
        if let Some(state) = self.states.get_mut(slot)
            && *state == (GpuSurfaceSlotState::HeldByMft { timestamp_100ns })
        {
            *state = GpuSurfaceSlotState::Free;
            self.released_count += 1;
        }
    }

    /// Whether the encoder keeps so many finished samples that capture is about
    /// to run out of surfaces.
    pub fn held_samples_starve_capture(&self) -> bool {
        let held = self
            .states
            .iter()
            .filter(|state| matches!(state, GpuSurfaceSlotState::HeldByMft { .. }))
            .count();
        held * 2 >= self.states.len()
    }

    pub fn quarantine(&mut self, slot: usize) -> Result<(), String> {
        let state = self.slot_state_mut(slot)?;
        *state = GpuSurfaceSlotState::Quarantined;
        Ok(())
    }

    /// After a failure the encoder may still be using these surfaces, so they are not
    /// used again. Returns how many.
    pub fn quarantine_busy_slots(&mut self) -> usize {
        let mut quarantined = 0usize;
        for state in &mut self.states {
            if *state != GpuSurfaceSlotState::Free && *state != GpuSurfaceSlotState::Quarantined {
                *state = GpuSurfaceSlotState::Quarantined;
                quarantined = quarantined.saturating_add(1);
            }
        }
        quarantined
    }

    pub fn snapshot(&self) -> GpuNv12PoolSnapshot {
        let free_slots = self
            .states
            .iter()
            .filter(|state| **state == GpuSurfaceSlotState::Free)
            .count();
        let quarantined_slots = self
            .states
            .iter()
            .filter(|state| **state == GpuSurfaceSlotState::Quarantined)
            .count();
        GpuNv12PoolSnapshot {
            capacity: self.states.len(),
            free_slots,
            busy_slots: self
                .states
                .len()
                .saturating_sub(free_slots + quarantined_slots),
            quarantined_slots,
            high_watermark: self.high_watermark,
            acquisition_counts: self.acquisition_counts.clone(),
            reuse_counts: self.reuse_counts.clone(),
            released_count: self.released_count,
        }
    }

    fn busy_slot_count(&self) -> usize {
        self.states
            .iter()
            .filter(|state| **state != GpuSurfaceSlotState::Free)
            .count()
    }

    fn slot_state_mut(&mut self, slot: usize) -> Result<&mut GpuSurfaceSlotState, String> {
        self.states
            .get_mut(slot)
            .ok_or_else(|| format!("GPU surface pool slot index {slot} is out of range"))
    }
}
