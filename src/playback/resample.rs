use anyhow::Result;
use rubato::{
    Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, WindowFunction,
    audioadapter_buffers::direct::InterleavedSlice,
};

pub(super) type Frame = [f32; 2];

const CHUNK_FRAMES: usize = 256;

pub(super) struct StereoResampler {
    filter: Async<f32>,
    input: Vec<Frame>,
    output: Vec<Frame>,
    filled: usize,
    delay: usize,
    input_rate: u64,
    output_rate: u64,
    received: u64,
    emitted: u64,
}

impl StereoResampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self> {
        let parameters = SincInterpolationParameters::new(192, WindowFunction::BlackmanHarris2)
            .oversampling_factor(64);
        let filter = Async::new_sinc(
            f64::from(output_rate) / f64::from(input_rate),
            1.0,
            &parameters,
            CHUNK_FRAMES,
            2,
            FixedAsync::Input,
        )?;
        Ok(Self {
            input: vec![[0.0; 2]; filter.input_frames_next()],
            output: vec![[0.0; 2]; filter.output_frames_max()],
            delay: filter.output_delay(),
            filter,
            input_rate: input_rate.into(),
            output_rate: output_rate.into(),
            received: 0,
            emitted: 0,
            filled: 0,
        })
    }

    pub fn push(&mut self, frame: Frame) -> Result<&[Frame]> {
        self.input[self.filled] = frame;
        self.filled += 1;
        self.received += 1;
        if self.filled == self.input.len() {
            self.process(None)
        } else {
            Ok(&[])
        }
    }

    pub fn tail(&mut self) -> Result<Option<&[Frame]>> {
        if self.emitted >= self.expected() {
            return Ok(None);
        }
        let last = Indexing::new().partial_len(self.filled);
        Ok(Some(self.process(Some(&last))?))
    }

    fn expected(&self) -> u64 {
        self.received.saturating_mul(self.output_rate) / self.input_rate
    }

    fn process(&mut self, last: Option<&Indexing>) -> Result<&[Frame]> {
        let expected = self.expected();
        let input = InterleavedSlice::new(self.input.as_flattened(), 2, self.input.len())?;
        let output_frames = self.output.len();
        let mut output =
            InterleavedSlice::new_mut(self.output.as_flattened_mut(), 2, output_frames)?;
        let (_, produced) = self.filter.process_into_buffer(&input, &mut output, last)?;
        let skip = self.delay.min(produced);
        self.delay -= skip;
        self.filled = 0;
        let frames = (produced - skip).min(expected.saturating_sub(self.emitted) as usize);
        self.emitted += frames as u64;
        Ok(&self.output[skip..skip + frames])
    }
}
