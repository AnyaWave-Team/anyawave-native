//! Surround to stereo. The centre has most of the voice, so it cannot just be left out: it goes to both sides, what is
//! behind and beside the listener to its own side, both 3 dB lower (ITU-R BS.775). The bass channel only repeats what the
//! others have. All of it is made quieter by as much as is needed for the sum of full channels to fit, as ffmpeg does.
use std::ops::{Add, Mul};
use symphonia::core::audio::Channels;

const DOWN: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// how much of each channel goes to the left and to the right, in the order in which a decoder gives them
fn shares(channels: Channels) -> Vec<[f32; 2]> {
    let left = Channels::REAR_LEFT | Channels::FRONT_LEFT_CENTRE | Channels::SIDE_LEFT | Channels::TOP_FRONT_LEFT | Channels::TOP_REAR_LEFT
        | Channels::REAR_LEFT_CENTRE | Channels::FRONT_LEFT_WIDE | Channels::FRONT_LEFT_HIGH;
    let right = Channels::REAR_RIGHT | Channels::FRONT_RIGHT_CENTRE | Channels::SIDE_RIGHT | Channels::TOP_FRONT_RIGHT | Channels::TOP_REAR_RIGHT
        | Channels::REAR_RIGHT_CENTRE | Channels::FRONT_RIGHT_WIDE | Channels::FRONT_RIGHT_HIGH;
    let mut v: Vec<[f32; 2]> = channels.iter().map(|c| {
        if c == Channels::FRONT_LEFT { [1.0, 0.0] } else if c == Channels::FRONT_RIGHT { [0.0, 1.0] }
        else if c == Channels::FRONT_CENTRE { [DOWN; 2] } else if left.contains(c) { [DOWN, 0.0] } else if right.contains(c) { [0.0, DOWN] }
        else if c == Channels::LFE1 || c == Channels::LFE2 { [0.0; 2] } else { [0.5; 2] }
    }).collect();
    let most = [0, 1].map(|s| v.iter().map(|g| g[s]).sum::<f32>()).into_iter().fold(1.0f32, f32::max);
    for g in v.iter_mut().flatten() { *g /= most; }
    v
}

/// interleaved samples of any number of channels, appended to `out` as stereo
pub fn to_stereo<S: Copy + From<f32> + Add<Output = S> + Mul<Output = S>>(inter: &[S], channels: Channels, out: &mut Vec<S>) {
    match channels.count() {
        0 => {}
        1 => for &s in inter { out.push(s); out.push(s); },
        2 => out.extend_from_slice(inter),
        n => {
            let shares = shares(channels);
            out.reserve(inter.len() / n * 2);
            for f in inter.chunks_exact(n) {
                let side = |s: usize| f.iter().zip(&shares).fold(S::from(0.0), |sum, (x, g)| sum + *x * S::from(g[s]));
                out.push(side(0));
                out.push(side(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_channel_is_heard_on_its_side_and_the_sum_fits() {
        let c = Channels::FRONT_LEFT | Channels::FRONT_RIGHT | Channels::FRONT_CENTRE | Channels::LFE1 | Channels::REAR_LEFT | Channels::REAR_RIGHT;
        let one = |i: usize| { let mut f = [0f32; 6]; f[i] = 1.0; let mut o = Vec::new(); to_stereo(&f, c, &mut o); (o[0], o[1]) };
        let (l, r, centre, back) = (one(0), one(1), one(2), one(4));
        assert!(l.0 > 0.4 && l.1 == 0.0 && r.1 == l.0 && centre.0 == centre.1 && (centre.0 / l.0 - DOWN).abs() < 1e-6, "{l:?} {r:?} {centre:?}");
        assert_eq!((back.0, back.1, one(3)), (centre.0, 0.0, (0.0, 0.0)));
        let mut o = Vec::new();
        to_stereo(&[1f32; 6], c, &mut o);
        assert!(o.iter().all(|x| (x - 1.0).abs() < 1e-6), "{o:?}");
        // stereo and mono stay as they are
        for (c, x, want) in [(Channels::FRONT_LEFT | Channels::FRONT_RIGHT, &[0.5f32, -0.5][..], [0.5f32, -0.5]), (Channels::FRONT_LEFT, &[0.5][..], [0.5, 0.5])] {
            let mut o = Vec::new();
            to_stereo(x, c, &mut o);
            assert_eq!(o, want);
        }
    }
}
