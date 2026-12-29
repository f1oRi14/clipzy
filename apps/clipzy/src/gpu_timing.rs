//! Measures how long the graphics card works on one step of the pipeline, for the
//! log. Only some frames are measured and nothing ever waits for the result.

use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_QUERY, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT,
    D3D11_QUERY_DESC, D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Query,
};

/// One measurement every this many frames.
const SAMPLE_INTERVAL: u32 = 15;

/// Average and longest time since the previous report.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct GpuStepTime {
    pub samples: u32,
    pub average_ms: f64,
    pub longest_ms: f64,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Measuring,
    /// Waiting for the card to finish the measured commands.
    Waiting,
}

pub struct GpuStepTimer {
    context: ID3D11DeviceContext,
    disjoint: ID3D11Query,
    start: ID3D11Query,
    end: ID3D11Query,
    state: State,
    frames: u32,
    samples: u32,
    total_ms: f64,
    longest_ms: f64,
}

impl GpuStepTimer {
    /// `None` if the driver has no timers; the step then goes unmeasured.
    pub fn new(device: &ID3D11Device, context: &ID3D11DeviceContext) -> Option<Self> {
        let query = |kind: D3D11_QUERY| {
            let desc = D3D11_QUERY_DESC {
                Query: kind,
                MiscFlags: 0,
            };
            let mut query = None;
            // SAFETY: the descriptor and the output outlive the call.
            unsafe { device.CreateQuery(&desc, Some(&mut query)) }.ok()?;
            query
        };
        Some(Self {
            context: context.clone(),
            disjoint: query(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
            start: query(D3D11_QUERY_TIMESTAMP)?,
            end: query(D3D11_QUERY_TIMESTAMP)?,
            state: State::Idle,
            frames: 0,
            samples: 0,
            total_ms: 0.0,
            longest_ms: 0.0,
        })
    }

    /// Call right before queueing the commands of the step.
    pub fn begin(&mut self) {
        if self.state == State::Waiting {
            self.collect();
        }
        self.frames = self.frames.wrapping_add(1);
        if self.state != State::Idle || !self.frames.is_multiple_of(SAMPLE_INTERVAL) {
            return;
        }
        // SAFETY: the queries belong to the device of this context.
        unsafe {
            self.context.Begin(&self.disjoint);
            self.context.End(&self.start);
        }
        self.state = State::Measuring;
    }

    /// Call right after queueing them.
    pub fn end(&mut self) {
        if self.state == State::Measuring {
            // SAFETY: as in `begin`, which started this measurement.
            unsafe {
                self.context.End(&self.end);
                self.context.End(&self.disjoint);
            }
            self.state = State::Waiting;
        }
    }

    fn collect(&mut self) {
        // A result that is not ready leaves its output untouched, and the
        // wrapper reports that as success, so zero means "not yet".
        let mut disjoint = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let (mut start, mut end) = (0_u64, 0_u64);
        let flags = D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32;
        // SAFETY: each output has the size its query documents.
        let results = unsafe {
            [
                self.context.GetData(
                    &self.disjoint,
                    Some(std::ptr::from_mut(&mut disjoint).cast()),
                    size_of_val(&disjoint) as u32,
                    flags,
                ),
                self.context.GetData(
                    &self.start,
                    Some(std::ptr::from_mut(&mut start).cast()),
                    size_of_val(&start) as u32,
                    flags,
                ),
                self.context.GetData(
                    &self.end,
                    Some(std::ptr::from_mut(&mut end).cast()),
                    size_of_val(&end) as u32,
                    flags,
                ),
            ]
        };
        if results.iter().any(Result::is_err) {
            self.state = State::Idle;
            return;
        }
        if disjoint.Frequency == 0 || start == 0 || end == 0 {
            return;
        }
        self.state = State::Idle;
        if disjoint.Disjoint.as_bool() || end < start {
            return;
        }
        let elapsed_ms = (end - start) as f64 * 1_000.0 / disjoint.Frequency as f64;
        self.samples += 1;
        self.total_ms += elapsed_ms;
        self.longest_ms = self.longest_ms.max(elapsed_ms);
    }

    /// Returns the measurements since the last call and starts over.
    pub fn take(&mut self) -> GpuStepTime {
        let time = GpuStepTime {
            samples: self.samples,
            average_ms: self.total_ms / f64::from(self.samples.max(1)),
            longest_ms: self.longest_ms,
        };
        (self.samples, self.total_ms, self.longest_ms) = (0, 0.0, 0.0);
        time
    }
}
