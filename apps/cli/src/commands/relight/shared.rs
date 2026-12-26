//! A shared display bank is a short, contiguous run at the end of
//! mdat. Exact edits use existing literal patches and the normal range
//! index. No media parser or new recipe type is needed on the peer.

use dits_core::recipe::Patch;

use super::*;
use crate::store::movie::Track;

pub(super) fn plan(
    reader: &mut (impl Read + Seek),
    track: &Track,
    size: u64,
    args: Option<&RelightArgs>,
) -> Result<(Vec<Patch>, Report)> {
    let profile = track.metadata.hevc.context("missing HEVC profile")?;
    let bank = track.metadata.shared.context("missing display bank")?;
    let channels = args.map(controls).unwrap_or_default();
    ensure!(
        args.is_none_or(|a| a.key.is_empty()),
        "shared display samples only support global settings. Prepare without --shared for \
         keyframes"
    );
    // The source pictures are immutable. During preparation, check every
    // hidden header. Later, the table parser checks every mapping and the
    // complete display bank is validated before planning any patches.
    if args.is_none() {
        let mut header = [0; 14];
        let mut pos = track.at;
        for (i, &len) in track.metadata.sizes.iter().step_by(2).enumerate() {
            reader.seek(SeekFrom::Start(pos))?;
            reader.read_exact(&mut header)?;
            weighted::hidden(&header, len, i as u32 % bank.period)
                .map_err(anyhow::Error::msg)
                .with_context(|| format!("unexpected source at frame {i}"))?;
            pos += u64::from(len);
        }
        ensure!(pos == bank.at, "inconsistent display bank");
    }
    let mut bytes = vec![0; bank.size() as usize];
    reader.seek(SeekFrom::Start(bank.at))?;
    reader.read_exact(&mut bytes)?;
    let color = weighted::has_color(&bytes).map_err(anyhow::Error::msg)?;
    let pattern = if color {
        channels.encode().to_vec()
    } else {
        ensure!(
            channels == Channels::lift(channels.offset[0]),
            "prepare a copy with --color for this setting"
        );
        weighted::control(channels.offset[0]).to_vec()
    };
    let palette = weighted::palette();
    let mut report = Report {
        retained_bytes: 0,
        index_bytes: 0,
        shared_slots: bank.count(),
        color,
        gains_128: channels.gain,
        offsets_8: channels.offset.map(Some),
        frames: bank.frames,
        depth: profile.depth,
        transquant_bypass: profile.bypass,
        input_bytes: size,
        changed_frames: 0,
        changed_positions: 0,
        recipe_bytes: 0,
        commit: None,
    };
    let mut patches = Vec::new();
    let mut template = None;
    for (i, data) in bytes.chunks_exact(bank.width as usize).enumerate() {
        let old = weighted::display(profile, color, data, i as u32, template)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("unrecognized shared sample {i}"))?;
        template.get_or_insert(data);
        if color {
            Channels::decode(old.try_into()?).map_err(anyhow::Error::msg)?;
        } else {
            ensure!(palette.iter().any(|p| p == old), "unknown brightness word in shared sample");
        }
        if old != pattern {
            report.changed_frames += bank.uses(i as u32);
            report.changed_positions +=
                old.iter().zip(&pattern).filter(|(x, y)| x != y).count() as u64;
            patches.push(Patch {
                at:     bank.at + i as u64 * u64::from(bank.width) + u64::from(WITHIN),
                remove: pattern.len() as u64,
                data:   pattern.clone(),
            });
        }
    }
    Ok((patches, report))
}
