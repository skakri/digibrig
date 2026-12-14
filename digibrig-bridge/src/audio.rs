//! Sound card capture and playback in 10 ms mono frames, through cpal: ALSA on Linux and
//! OpenWrt, WASAPI on Windows, CoreAudio on macOS.

use anyhow::{Context, Result, bail};
use cpal::{
    DeviceId, FromSample, Sample, SampleFormat, SizedSample, StreamConfig, SupportedStreamConfigRange,
    traits::{DeviceTrait, HostTrait, StreamTrait},
};

use crate::{FRAME_SAMPLES, SAMPLE_RATE};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
}

/// Find a device by its cpal ID, such as `alsa:hw:CARD=0,DEV=0`, by that ID without the host
/// on the default host (`hw:0,0`), by an ALSA card name (`hw:Device,0`), or by a unique part of
/// its description.
pub fn find_device(query: &str, direction: Direction) -> Result<cpal::Device> {
    let host = cpal::default_host();
    let ids = [
        Some(query.to_owned()),
        Some(format!("{}:{query}", host.id())),
        alsa_card_numbered(query.strip_prefix("alsa:").unwrap_or(query), alsa_card_number),
    ];
    for id in ids.into_iter().flatten().filter_map(|id| id.parse::<DeviceId>().ok()) {
        if let Some(device) = host.device_by_id(&id) {
            return Ok(device);
        }
    }
    let devices = match direction {
        Direction::Input => host.input_devices()?,
        Direction::Output => host.output_devices()?,
    };
    let mut matching = devices.filter(|device| {
        device.description().is_ok_and(|description| description.to_string().contains(query))
    });
    let device = matching.next().with_context(|| format!("audio device {query:?} not found"))?;
    if matching.next().is_some() {
        bail!("audio device name {query:?} is ambiguous");
    }
    Ok(device)
}

/// cpal lists ALSA's direct `hw` and `plughw` devices by card number only, but a USB card's
/// number can change when it reconnects while its name stays. `hw:Device,0` or
/// `hw:CARD=Device,DEV=0` becomes `alsa:hw:CARD=<number>,DEV=0` with the card's number now.
fn alsa_card_numbered(name: &str, number_of: impl Fn(&str) -> Option<u32>) -> Option<String> {
    let (prefix, rest) = name.split_once(':')?;
    if !matches!(prefix, "hw" | "plughw") {
        return None;
    }
    let (card, device) = rest.split_once(',').unwrap_or((rest, "0"));
    let card = card.trim().trim_start_matches("CARD=");
    let device = device.trim().trim_start_matches("DEV=");
    if card.parse::<u32>().is_ok() || device.parse::<u32>().is_err() {
        return None;
    }
    Some(format!("alsa:{prefix}:CARD={},DEV={device}", number_of(card)?))
}

/// An ALSA card's current number: `/proc/asound/<name>` links to `card<number>`.
#[cfg(target_os = "linux")]
fn alsa_card_number(name: &str) -> Option<u32> {
    let link = std::fs::read_link(format!("/proc/asound/{name}")).ok()?;
    link.to_str()?.strip_prefix("card")?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn alsa_card_number(_name: &str) -> Option<u32> {
    None
}

/// Each input and output device as "input|output: description [ID]", for choosing one.
pub fn list() -> Result<Vec<String>> {
    let host = cpal::default_host();
    let mut lines = Vec::new();
    for (kind, devices) in [("input", host.input_devices()?), ("output", host.output_devices()?)] {
        for device in devices {
            lines.push(format!("{kind}: {} [{}]", device.description()?, device.id()?));
        }
    }
    Ok(lines)
}

/// A 48 kHz configuration in i16 or f32, with callbacks of `period_frames` if given.
fn config(
    mut configs: impl Iterator<Item = SupportedStreamConfigRange>,
    period_frames: Option<u32>,
) -> Result<(StreamConfig, SampleFormat)> {
    let range = configs
        .find(|c| {
            matches!(c.sample_format(), SampleFormat::I16 | SampleFormat::F32)
                && c.min_sample_rate() <= SAMPLE_RATE
                && c.max_sample_rate() >= SAMPLE_RATE
        })
        .context("the device must support 48 kHz i16 or f32 audio")?
        .with_sample_rate(SAMPLE_RATE);
    let mut config = range.config();
    if let Some(frames) = period_frames {
        config.buffer_size = cpal::BufferSize::Fixed(frames);
    }
    Ok((config, range.sample_format()))
}

/// Start capturing. `frame` receives each 10 ms of the first channel, on the audio thread:
/// it must not block.
pub fn capture(
    device: &cpal::Device,
    period_frames: Option<u32>,
    frame: impl FnMut(&[i16; FRAME_SAMPLES]) + Send + 'static,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream> {
    let (config, format) = config(device.supported_input_configs()?, period_frames)?;
    let stream = match format {
        SampleFormat::I16 => build_capture::<i16>(device, config, frame, error)?,
        SampleFormat::F32 => build_capture::<f32>(device, config, frame, error)?,
        _ => unreachable!("config() accepts only i16 and f32"),
    };
    stream.play()?;
    Ok(stream)
}

fn build_capture<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut frame: impl FnMut(&[i16; FRAME_SAMPLES]) + Send + 'static,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream>
where
    T: SizedSample,
    i16: FromSample<T>,
{
    let channels = usize::from(config.channels);
    let mut collected = [0_i16; FRAME_SAMPLES];
    let mut filled = 0;
    let reset = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mark = reset.clone();
    let mut error = error;
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            // A partial frame must never splice audio from opposite sides of an xrun.
            if reset.swap(false, std::sync::atomic::Ordering::AcqRel) {
                filled = 0;
            }
            for sample in data.chunks(channels).map(|samples| i16::from_sample(samples[0])) {
                collected[filled] = sample;
                filled += 1;
                if filled == FRAME_SAMPLES {
                    frame(&collected);
                    filled = 0;
                }
            }
        },
        move |failure: cpal::Error| {
            if failure.kind() == cpal::ErrorKind::Xrun {
                mark.store(true, std::sync::atomic::Ordering::Release);
            }
            error(failure);
        },
        None,
    )?)
}

/// Start playing. `render` fills each 10 ms when the device needs it, on the audio thread: it
/// must not block. Every channel gets the same mono sample.
pub fn playback(
    device: &cpal::Device,
    period_frames: Option<u32>,
    render: impl FnMut(&mut [i16; FRAME_SAMPLES]) + Send + 'static,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream> {
    playback_with_epoch(device, period_frames, || 0, {
        let mut render = render;
        move |frame| { render(frame); 0 }
    }, error)
}

/// Discard an unfinished software frame when the control thread flushes audio.
/// The renderer returns the epoch actually rendered, which can change during drain.
pub fn playback_with_epoch(
    device: &cpal::Device,
    period_frames: Option<u32>,
    epoch: impl Fn() -> u64 + Send + 'static,
    render: impl FnMut(&mut [i16; FRAME_SAMPLES]) -> u64 + Send + 'static,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream> {
    let (config, format) = config(device.supported_output_configs()?, period_frames)?;
    let stream = match format {
        SampleFormat::I16 => build_playback::<i16>(device, config, epoch, render, error)?,
        SampleFormat::F32 => build_playback::<f32>(device, config, epoch, render, error)?,
        _ => unreachable!("config() accepts only i16 and f32"),
    };
    stream.play()?;
    Ok(stream)
}

fn build_playback<T>(
    device: &cpal::Device,
    config: StreamConfig,
    epoch: impl Fn() -> u64 + Send + 'static,
    render: impl FnMut(&mut [i16; FRAME_SAMPLES]) -> u64 + Send + 'static,
    error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream>
where
    T: SizedSample + FromSample<i16>,
{
    let channels = usize::from(config.channels);
    let mut next = playback_samples(epoch, render);
    Ok(device.build_output_stream(
        config,
        move |data: &mut [T], _: &_| {
            for samples in data.chunks_mut(channels) {
                samples.fill(T::from_sample(next()));
            }
        },
        error,
        None,
    )?)
}

fn playback_samples(
    epoch: impl Fn() -> u64,
    mut render: impl FnMut(&mut [i16; FRAME_SAMPLES]) -> u64,
) -> impl FnMut() -> i16 {
    let mut rendered = [0_i16; FRAME_SAMPLES];
    let mut position = FRAME_SAMPLES;
    let mut rendered_epoch = 0;
    move || {
        if position == FRAME_SAMPLES || rendered_epoch != epoch() {
            rendered_epoch = render(&mut rendered);
            if rendered_epoch != epoch() {
                rendered.fill(0);
            }
            position = 0;
        }
        let sample = rendered[position];
        position += 1;
        sample
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn flush_discards_partial_and_in_flight_frames() {
        let epoch = std::cell::Cell::new(1);
        let mut next = super::playback_samples(|| epoch.get(), |frame| {
            let generation = epoch.get();
            frame.fill(generation as i16);
            if generation == 3 {
                epoch.set(4);
            }
            generation
        });
        assert_eq!(next(), 1);
        epoch.set(2);
        assert_eq!(next(), 2);
        epoch.set(3);
        assert_eq!(next(), 0);
        assert_eq!(next(), 4);
    }


    use super::alsa_card_numbered;

    #[test]
    fn alsa_card_names_become_current_numbers() {
        let digirig = |name: &str| (name == "Device").then_some(3);
        assert_eq!(alsa_card_numbered("hw:Device,0", digirig).as_deref(), Some("alsa:hw:CARD=3,DEV=0"));
        assert_eq!(alsa_card_numbered("hw:CARD=Device,DEV=1", digirig).as_deref(), Some("alsa:hw:CARD=3,DEV=1"));
        assert_eq!(alsa_card_numbered("plughw:Device", digirig).as_deref(), Some("alsa:plughw:CARD=3,DEV=0"));
        // Already numbered, another plugin, an unknown card or a malformed device: not ours to map.
        assert_eq!(alsa_card_numbered("hw:0,0", digirig), None);
        assert_eq!(alsa_card_numbered("front:CARD=Device,DEV=0", digirig), None);
        assert_eq!(alsa_card_numbered("hw:Other,0", digirig), None);
        assert_eq!(alsa_card_numbered("hw:Device,x", digirig), None);
        assert_eq!(alsa_card_numbered("USB Audio", digirig), None);
    }
}
