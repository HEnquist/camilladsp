// CamillaDSP - A flexible tool for processing audio
// Copyright (C) 2026 Henrik Enquist
//
// This file is part of CamillaDSP.
//
// CamillaDSP is free software; you can redistribute it and/or modify it
// under the terms of either:
//
// a) the GNU General Public License version 3,
//    or
// b) the Mozilla Public License Version 2.0.
//
// You should have received copies of the GNU General Public License and the
// Mozilla Public License along with this program. If not, see
// <https://www.gnu.org/licenses/> and <https://www.mozilla.org/MPL/2.0/>.

use crate::config;
use crate::filters::Filter;
use crate::filters::biquad;

// Sample format
//type SmpFmt = i16;
use crate::CamillaFloat;
use crate::config::finite;
use num_complex::Complex;

/// The NPointPeq expansion and parameter validation live in `camilladsp-schema`.
pub use camilladsp_schema::filters::biquadcombo::{npeq_sections, validate_config};

/// A biquad combo is a cascade, so it has no runtime form of its own. It is
/// expanded into stages at build time and compiled into the cascade of the
/// filter step around it, which is what lets a combo and the loose biquads
/// beside it share one canon.
fn butterworth_q(order: usize) -> Vec<f64> {
    let odd = !order.is_multiple_of(2);
    let pi = std::f64::consts::PI;
    let n_so = order / 2;
    let mut qvalues = Vec::with_capacity(n_so + usize::from(odd));
    for n in 0..n_so {
        let q = 1.0 / (2.0 * (pi / (order as f64) * (n as f64 + 0.5)).sin());
        qvalues.push(q);
    }
    if odd {
        qvalues.push(-1.0);
    }
    qvalues
}

fn make_highpass(fs: usize, freq: f64, qvalues: Vec<f64>) -> Vec<biquad::Biquad> {
    let mut filters = Vec::with_capacity(qvalues.len());
    for q in qvalues.iter() {
        let filtconf = if q >= &0.0 {
            config::BiquadParameters::Highpass {
                freq: finite!(freq),
                q: finite!(*q),
            }
        } else {
            config::BiquadParameters::HighpassFO {
                freq: finite!(freq),
            }
        };
        let coeffs = biquad::BiquadCoefficients::from_config(fs, filtconf);
        let filt = biquad::Biquad::new("", fs, coeffs);
        filters.push(filt);
    }
    filters
}

fn make_lowpass(fs: usize, freq: f64, qvalues: Vec<f64>) -> Vec<biquad::Biquad> {
    let mut filters = Vec::with_capacity(qvalues.len());
    for q in qvalues.iter() {
        let filtconf = if q >= &0.0 {
            config::BiquadParameters::Lowpass {
                freq: finite!(freq),
                q: finite!(*q),
            }
        } else {
            config::BiquadParameters::LowpassFO {
                freq: finite!(freq),
            }
        };
        let coeffs = biquad::BiquadCoefficients::from_config(fs, filtconf);
        let filt = biquad::Biquad::new("", fs, coeffs);
        filters.push(filt);
    }
    filters
}

/// Sum of two numbers, and the rounding error of that sum.
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let z = s - a;
    (s, (a - (s - z)) + (b - z))
}

/// Product of two numbers, and the rounding error of that product.
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    (p, a.mul_add(b, -p))
}

/// Value of a polynomial with real coefficients at a complex point, by Horner's scheme with
/// the rounding errors carried along. The result is about as accurate as if it was computed
/// with twice the precision, which the poles of the higher orders need. Each coefficient is
/// given as a rounded part and a remainder, lowest power first.
fn compensated_horner(coeffs: &[(f64, f64)], s: Complex<f64>) -> Complex<f64> {
    let (top, top_rest) = coeffs[coeffs.len() - 1];
    let mut value = Complex::new(top, 0.0);
    let mut error = Complex::new(top_rest, 0.0);
    for &(a, a_rest) in coeffs.iter().rev().skip(1) {
        let (p1, e1) = two_prod(value.re, s.re);
        let (p2, e2) = two_prod(value.im, s.im);
        let (p3, e3) = two_prod(value.re, s.im);
        let (p4, e4) = two_prod(value.im, s.re);
        let (re, f1) = two_sum(p1, -p2);
        let (im, f2) = two_sum(p3, p4);
        let (re, g1) = two_sum(re, a);
        error = error * s + Complex::new(e1 - e2 + f1 + g1 + a_rest, e3 + e4 + f2);
        value = Complex::new(re, im);
    }
    value + error
}

/// Frequency factor and Q of each section of a Bessel lowpass, normalized to -3 dB at 1.
/// Odd orders get one first order section, which has no Q.
///
/// The poles are the roots of the reverse Bessel polynomial, found with Durand-Kerner
/// iteration. Each pair of complex poles makes one section, and the real pole of an odd
/// order makes the first order section.
fn bessel_prototype(order: usize) -> Vec<(f64, Option<f64>)> {
    if order == 0 {
        return Vec::new();
    }
    // Coefficients of the reverse Bessel polynomial, a_k = (2n-k)! / (2^(n-k) k! (n-k)!).
    // Each one is found from the next, starting with a_n = 1, to avoid large factorials.
    // They are integers that outgrow f64 above order 15, so they are found exactly and
    // stored as a rounded part and the remainder.
    let mut exact = vec![1u128; order + 1];
    for k in (0..order).rev() {
        exact[k] = exact[k + 1] * ((2 * order - k) * (k + 1)) as u128 / (2 * (order - k)) as u128;
    }
    let coeffs: Vec<(f64, f64)> = exact
        .iter()
        .map(|&a| {
            let hi = a as f64;
            (hi, (a as i128 - hi as i128) as f64)
        })
        .collect();
    let eval = |s: Complex<f64>| compensated_horner(&coeffs, s);

    // The geometric mean of the pole magnitudes is a_0^(1/n). Start with the poles spread
    // evenly over the left half of a circle with that radius.
    let radius = coeffs[0].0.powf(1.0 / order as f64);
    let mut poles: Vec<Complex<f64>> = (0..order)
        .map(|k| {
            let angle = std::f64::consts::PI * (0.5 + (k as f64 + 0.5) / order as f64);
            Complex::from_polar(radius, angle)
        })
        .collect();
    for _ in 0..200 {
        let mut max_step: f64 = 0.0;
        for i in 0..order {
            let denom = (0..order)
                .filter(|&j| j != i)
                .fold(Complex::new(1.0, 0.0), |acc, j| acc * (poles[i] - poles[j]));
            let step = eval(poles[i]) / denom;
            poles[i] -= step;
            max_step = max_step.max(step.norm() / poles[i].norm());
        }
        if max_step < 1e-14 {
            break;
        }
    }

    // Scale the poles so that the magnitude is -3 dB at 1, by bisection.
    let gain_squared = |w: f64| {
        poles
            .iter()
            .map(|p| p.norm_sqr() / (Complex::new(0.0, w) - p).norm_sqr())
            .product::<f64>()
    };
    let mut upper = 1.0;
    while gain_squared(upper) > 0.5 {
        upper *= 2.0;
    }
    let mut lower = 0.0;
    for _ in 0..100 {
        let mid = 0.5 * (lower + upper);
        if gain_squared(mid) > 0.5 {
            lower = mid;
        } else {
            upper = mid;
        }
    }
    let w_3db = 0.5 * (lower + upper);

    // The real pole, if any, is the one closest to the real axis. Of the rest, the ones
    // above the axis each stand for a conjugate pair.
    poles.sort_by(|a, b| a.im.abs().total_cmp(&b.im.abs()));
    let mut sections = Vec::with_capacity(order.div_ceil(2));
    if order % 2 == 1 {
        sections.push((poles[0].norm() / w_3db, None));
    }
    for p in poles[order % 2..].iter().filter(|p| p.im > 0.0) {
        sections.push((p.norm() / w_3db, Some(p.norm() / (-2.0 * p.re))));
    }
    sections
}

/// The biquads of a Bessel filter. The order is checked by `validate_config`.
///
/// The sections are placed so that the bilinear transform of the whole cascade has its
/// -3 dB point at `freq`, which keeps every section below the Nyquist frequency.
fn bessel_sections(
    fs: usize,
    freq: f64,
    order: usize,
    highpass: bool,
) -> Vec<config::BiquadParameters> {
    let fs = fs as f64;
    let warped = (std::f64::consts::PI * freq / fs).tan();
    bessel_prototype(order)
        .into_iter()
        .map(|(factor, q)| {
            let ratio = if highpass { 1.0 / factor } else { factor };
            let freq = finite!(fs / std::f64::consts::PI * (ratio * warped).atan());
            let q = q.map(|q| finite!(q));
            match (highpass, q) {
                (true, Some(q)) => config::BiquadParameters::Highpass { freq, q },
                (true, None) => config::BiquadParameters::HighpassFO { freq },
                (false, Some(q)) => config::BiquadParameters::Lowpass { freq, q },
                (false, None) => config::BiquadParameters::LowpassFO { freq },
            }
        })
        .collect()
}

fn make_bessel(fs: usize, freq: f64, order: usize, highpass: bool) -> Vec<biquad::Biquad> {
    bessel_sections(fs, freq, order, highpass)
        .into_iter()
        .map(|params| {
            let coeffs = biquad::BiquadCoefficients::from_config(fs, params);
            biquad::Biquad::new("", fs, coeffs)
        })
        .collect()
}

fn linkwitzriley_q(order: usize) -> Vec<f64> {
    let mut q_temp = butterworth_q(order / 2);
    let mut qvalues;
    if !order.is_multiple_of(4) {
        q_temp.pop();
        qvalues = q_temp.clone();
        qvalues.append(&mut q_temp);
        qvalues.push(0.5);
    } else {
        qvalues = q_temp.clone();
        qvalues.append(&mut q_temp);
    }
    qvalues
}

fn make_tilt(fs: usize, gain: f64) -> Vec<biquad::Biquad> {
    let gain_low = -gain / 2.0;
    let gain_high = gain / 2.0;
    let lsconf = config::BiquadParameters::Lowshelf(config::ShelfSteepness::Q {
        freq: finite!(110.0),
        q: finite!(0.35),
        gain: finite!(gain_low),
    });
    let hsconf = config::BiquadParameters::Highshelf(config::ShelfSteepness::Q {
        freq: finite!(3500.0),
        q: finite!(0.35),
        gain: finite!(gain_high),
    });
    let mut filters = Vec::with_capacity(2);
    let lscoeffs = biquad::BiquadCoefficients::from_config(fs, lsconf);
    let lsfilt = biquad::Biquad::new("", fs, lscoeffs);
    filters.push(lsfilt);
    let hscoeffs = biquad::BiquadCoefficients::from_config(fs, hsconf);
    let hsfilt = biquad::Biquad::new("", fs, hscoeffs);
    filters.push(hsfilt);
    filters
}

fn make_npeq(samplerate: usize, bands: &[config::PeqBand]) -> Vec<biquad::Biquad> {
    let sections = npeq_sections(bands);
    let mut filters = Vec::with_capacity(sections.len());
    for (params, band) in sections.into_iter().zip(bands.iter()) {
        // A band with no significant gain does nothing, so leave it out.
        if band.gain.abs() <= 0.001 {
            continue;
        }
        let coeffs = biquad::BiquadCoefficients::from_config(samplerate, params);
        filters.push(biquad::Biquad::new("", samplerate, coeffs));
    }
    filters
}

fn make_graphic(
    samplerate: usize,
    freq_min: f32,
    freq_max: f32,
    gains: &[f32],
) -> Vec<biquad::Biquad> {
    let bands = gains.len();
    let mut filters = Vec::with_capacity(bands);

    let f_min_log = freq_min.log2();
    let f_max_log = freq_max.log2();
    let bw = (f_max_log - f_min_log) / bands as f32;
    for (band, gain) in gains.iter().enumerate() {
        if gain.abs() > 0.001 {
            let freq_log = f_min_log + (band as f32 + 0.5) * bw;
            let freq = 2.0_f32.powf(freq_log);
            let filtconf = config::BiquadParameters::Peaking(config::PeakingWidth::Bandwidth {
                freq: finite!(freq as f64),
                bandwidth: finite!(bw as f64),
                gain: finite!(*gain as f64),
            });
            let coeffs = biquad::BiquadCoefficients::from_config(samplerate, filtconf);
            let filt = biquad::Biquad::new("", samplerate, coeffs);
            filters.push(filt);
        }
    }
    filters
}

/// The biquad stages this combo expands to.
///
/// The count depends on the parameters, and can be zero: `make_graphic`
/// drops any band that is flat. It also changes on reload, since
/// `config_diff` only rebuilds the pipeline when a filter changes type.
pub fn stages(samplerate: usize, parameters: config::BiquadComboParameters) -> Vec<biquad::Biquad> {
    match parameters {
        config::BiquadComboParameters::LinkwitzRileyHighpass { order, freq } => {
            let qvalues = linkwitzriley_q(order);
            make_highpass(samplerate, freq.get(), qvalues)
        }
        config::BiquadComboParameters::LinkwitzRileyLowpass { order, freq } => {
            let qvalues = linkwitzriley_q(order);
            make_lowpass(samplerate, freq.get(), qvalues)
        }
        config::BiquadComboParameters::ButterworthHighpass { order, freq } => {
            let qvalues = butterworth_q(order);
            make_highpass(samplerate, freq.get(), qvalues)
        }
        config::BiquadComboParameters::ButterworthLowpass { order, freq } => {
            let qvalues = butterworth_q(order);
            make_lowpass(samplerate, freq.get(), qvalues)
        }
        config::BiquadComboParameters::BesselHighpass { order, freq } => {
            make_bessel(samplerate, freq.get(), order, true)
        }
        config::BiquadComboParameters::BesselLowpass { order, freq } => {
            make_bessel(samplerate, freq.get(), order, false)
        }
        config::BiquadComboParameters::Tilt { gain } => make_tilt(samplerate, gain.get()),
        config::BiquadComboParameters::NPointPeq { bands } => make_npeq(samplerate, &bands),
        config::BiquadComboParameters::GraphicEqualizer(params) => make_graphic(
            samplerate,
            params.freq_min(),
            params.freq_max(),
            &params.gains(),
        ),
    }
}

/// A combo as a filter of its own, rather than compiled into the cascade of
/// its step.
///
/// It is still a cascade, so it runs as its own canon. It only misses the
/// depth it would have gained from the biquads either side of it, and the
/// channel axis, which needs a step that reaches several channels at once.
///
/// Nothing in `Pipeline::from_config` builds one: a combo is biquad-based, so
/// it always lands in a run that compiles, and the per-channel chains that
/// would hold this are only built for runs that do not. It exists because
/// `FilterGroup::from_config` is public and a library user can hand it a combo
/// directly. Do not read its presence as a pipeline path that is still taken.
#[derive(Clone, Debug)]
pub struct Combo {
    name: String,
    samplerate: usize,
    stages: Vec<biquad::Biquad>,
}

impl Combo {
    pub fn new(name: &str, samplerate: usize, stages: Vec<biquad::Biquad>) -> Self {
        Combo {
            name: name.to_string(),
            samplerate,
            stages,
        }
    }
}

impl Filter for Combo {
    fn name(&self) -> &str {
        &self.name
    }

    fn process_waveform(&mut self, waveform: &mut [CamillaFloat]) {
        biquad::process_mono_cascade(&mut self.stages, waveform);
    }

    fn update_parameters(&mut self, conf: config::Filter) {
        if let config::Filter::BiquadCombo {
            parameters: conf, ..
        } = conf
        {
            self.stages = stages(self.samplerate, conf);
        } else {
            // This should never happen unless there is a bug somewhere else
            panic!("Invalid config change!");
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config;
    use crate::config::finite;
    use crate::filters::Filter;
    use crate::filters::biquad;
    use crate::filters::biquadcombo;

    fn is_close(left: f64, right: f64, maxdiff: f64) -> bool {
        println!("{left} - {right}");
        (left - right).abs() < maxdiff
    }

    fn compare_vecs(left: Vec<f64>, right: Vec<f64>, maxdiff: f64) -> bool {
        for (val_l, val_r) in left.iter().zip(right.iter()) {
            if !is_close(*val_l, *val_r, maxdiff) {
                return false;
            }
        }
        true
    }
    #[test]
    fn make_butterworth_2() {
        let q = biquadcombo::butterworth_q(2);
        let expect = vec![0.707];
        assert!(q.len() == 1);
        assert!(compare_vecs(q, expect, 0.01));
    }

    #[test]
    fn make_butterworth_5() {
        let q = biquadcombo::butterworth_q(5);
        let expect = vec![1.62, 0.62, -1.0];
        assert!(q.len() == 3);
        assert!(compare_vecs(q, expect, 0.01));
    }

    #[test]
    fn make_butterworth_8() {
        let q = biquadcombo::butterworth_q(8);
        let expect = vec![2.56, 0.9, 0.6, 0.51];
        assert!(q.len() == 4);
        assert!(compare_vecs(q, expect, 0.01));
    }

    #[test]
    fn make_lr4() {
        let q = biquadcombo::linkwitzriley_q(4);
        let expect = vec![0.707, 0.707];
        assert!(q.len() == 2);
        assert!(compare_vecs(q, expect, 0.01));
    }

    #[test]
    fn make_lr6() {
        let q = biquadcombo::linkwitzriley_q(10);
        let expect = vec![1.62, 0.62, 1.62, 0.62, 0.5];
        assert!(q.len() == 5);
        assert!(compare_vecs(q, expect, 0.01));
    }

    #[test]
    fn check_lr() {
        let fs = 48000;
        let okconf = config::BiquadComboParameters::LinkwitzRileyHighpass {
            freq: finite!(1000.0),
            order: 6,
        };
        assert!(biquadcombo::validate_config(fs, &okconf).is_ok());
        let badconf1 = config::BiquadComboParameters::LinkwitzRileyHighpass {
            freq: finite!(1000.0),
            order: 5,
        };
        assert!(biquadcombo::validate_config(fs, &badconf1).is_err());
        let badconf2 = config::BiquadComboParameters::LinkwitzRileyHighpass {
            freq: finite!(1000.0),
            order: 0,
        };
        assert!(biquadcombo::validate_config(fs, &badconf2).is_err());
        let badconf3 = config::BiquadComboParameters::LinkwitzRileyHighpass {
            freq: finite!(0.0),
            order: 2,
        };
        assert!(biquadcombo::validate_config(fs, &badconf3).is_err());
        let badconf4 = config::BiquadComboParameters::LinkwitzRileyHighpass {
            freq: finite!(25000.0),
            order: 2,
        };
        assert!(biquadcombo::validate_config(fs, &badconf4).is_err());
    }

    #[test]
    fn check_butterworth() {
        let fs = 48000;
        let okconf1 = config::BiquadComboParameters::ButterworthHighpass {
            freq: finite!(1000.0),
            order: 6,
        };
        assert!(biquadcombo::validate_config(fs, &okconf1).is_ok());
        let okconf2 = config::BiquadComboParameters::ButterworthHighpass {
            freq: finite!(1000.0),
            order: 5,
        };
        assert!(biquadcombo::validate_config(fs, &okconf2).is_ok());
        let badconf = config::BiquadComboParameters::ButterworthHighpass {
            freq: finite!(1000.0),
            order: 0,
        };
        assert!(biquadcombo::validate_config(fs, &badconf).is_err());
        let badconf3 = config::BiquadComboParameters::ButterworthHighpass {
            freq: finite!(0.0),
            order: 2,
        };
        assert!(biquadcombo::validate_config(fs, &badconf3).is_err());
        let badconf4 = config::BiquadComboParameters::ButterworthHighpass {
            freq: finite!(25000.0),
            order: 2,
        };
        assert!(biquadcombo::validate_config(fs, &badconf4).is_err());
    }

    #[test]
    fn check_bessel() {
        let fs = 48000;
        for order in 1..=20 {
            let okconf = config::BiquadComboParameters::BesselLowpass {
                freq: finite!(20000.0),
                order,
            };
            assert!(biquadcombo::validate_config(fs, &okconf).is_ok());
        }
        for order in [0, 21, 30] {
            let badconf = config::BiquadComboParameters::BesselHighpass {
                freq: finite!(1000.0),
                order,
            };
            assert!(biquadcombo::validate_config(fs, &badconf).is_err());
        }
        let badconf2 = config::BiquadComboParameters::BesselLowpass {
            freq: finite!(0.0),
            order: 4,
        };
        assert!(biquadcombo::validate_config(fs, &badconf2).is_err());
        let badconf3 = config::BiquadComboParameters::BesselLowpass {
            freq: finite!(25000.0),
            order: 4,
        };
        assert!(biquadcombo::validate_config(fs, &badconf3).is_err());
    }

    #[test]
    fn bessel_prototype_matches_table() {
        // Frequency factors and Q values from the table that used to be in filterfunctions.md.
        let table: [&[(f64, Option<f64>)]; 8] = [
            &[(1.0, None)],
            &[(1.27201964951, Some(0.57735026919))],
            &[(1.32267579991, None), (1.44761713315, Some(0.691046625825))],
            &[
                (1.60335751622, Some(0.805538281842)),
                (1.43017155999, Some(0.521934581669)),
            ],
            &[
                (1.50231627145, None),
                (1.75537777664, Some(0.916477373948)),
                (1.5563471223, Some(0.563535620851)),
            ],
            &[
                (1.9047076123, Some(1.02331395383)),
                (1.68916826762, Some(0.611194546878)),
                (1.60391912877, Some(0.510317824749)),
            ],
            &[
                (1.68436817927, None),
                (2.04949090027, Some(1.12625754198)),
                (1.82241747886, Some(0.660821389297)),
                (1.71635604487, Some(0.5323556979)),
            ],
            &[
                (2.18872623053, Some(1.22566942541)),
                (1.95319575902, Some(0.710852074442)),
                (1.8320926012, Some(0.559609164796)),
                (1.77846591177, Some(0.505991069397)),
            ],
        ];
        for (n, expected) in table.iter().enumerate() {
            let mut sections = biquadcombo::bessel_prototype(n + 1);
            sections.sort_by(|a, b| b.1.unwrap_or(f64::MAX).total_cmp(&a.1.unwrap_or(f64::MAX)));
            assert_eq!(sections.len(), expected.len());
            for ((factor, q), (exp_factor, exp_q)) in sections.iter().zip(expected.iter()) {
                assert!(is_close(*factor, *exp_factor, 1e-9));
                assert_eq!(q.is_some(), exp_q.is_some());
                assert!(is_close(q.unwrap_or(0.0), exp_q.unwrap_or(0.0), 1e-9));
            }
        }
    }

    #[test]
    fn bessel_prototype_order_zero_is_empty() {
        assert!(biquadcombo::bessel_prototype(0).is_empty());
    }

    /// Check the sections of an even order against reference values, sorted by falling Q.
    fn check_bessel_prototype(order: usize, expected: &[(f64, f64)]) {
        let mut sections = biquadcombo::bessel_prototype(order);
        sections.sort_by(|a, b| b.1.unwrap_or(f64::MAX).total_cmp(&a.1.unwrap_or(f64::MAX)));
        assert_eq!(sections.len(), expected.len());
        for ((factor, q), (exp_factor, exp_q)) in sections.iter().zip(expected.iter()) {
            assert!(is_close(*factor, *exp_factor, 1e-12));
            assert!(is_close(q.unwrap(), *exp_q, 1e-12));
        }
    }

    #[test]
    fn bessel_prototype_matches_scipy_order_12() {
        // From scipy.signal.bessel(12, 1, analog=True, norm='mag', output='zpk'),
        // as |p| and |p| / (-2 Re p) of each pole above the real axis.
        let expected = [
            (2.69298925083803, 1.59465693507182),
            (2.43912611431521, 0.905947107023594),
            (2.28431825398641, 0.684008068145234),
            (2.18496722638741, 0.579367238622549),
            (2.12472538472723, 0.52593620203799),
            (2.09613322543839, 0.502755558194361),
        ];
        check_bessel_prototype(12, &expected);
    }

    #[test]
    fn bessel_prototype_matches_scipy_order_20() {
        // From scipy.signal.bessel(20, 1, analog=True, norm='mag', output='zpk'),
        // as |p| and |p| / (-2 Re p) of each pole above the real axis.
        let expected = [
            (3.52333123462264, 2.23926560630483),
            (3.25877569753006, 1.2611712097289),
            (3.07894353170863, 0.932397290592143),
            (2.94580437690991, 0.764647795471252),
            (2.84438322029482, 0.664052533945847),
            (2.76691063419017, 0.598921815184903),
            (2.70881508108652, 0.555480465440875),
            (2.66724443349205, 0.526848538294762),
            (2.64040479300884, 0.509345941821393),
            (2.62723324078099, 0.501021591419959),
        ];
        check_bessel_prototype(20, &expected);
    }

    #[test]
    fn make_bessel_sections() {
        // One section per two orders, and a first order section for odd orders only.
        for order in 1..=20 {
            for highpass in [false, true] {
                let sections = biquadcombo::bessel_sections(48000, 1000.0, order, highpass);
                assert_eq!(sections.len(), order.div_ceil(2));
                let first_order = sections
                    .iter()
                    .filter(|s| {
                        matches!(
                            s,
                            config::BiquadParameters::LowpassFO { .. }
                                | config::BiquadParameters::HighpassFO { .. }
                        )
                    })
                    .count();
                assert_eq!(first_order, order % 2);
            }
        }
    }

    /// Gain in dB of a cascade of biquads at a frequency.
    fn cascade_gain(sections: &[config::BiquadParameters], f: f64, fs: usize) -> f64 {
        let z = (num_complex::Complex::i() * 2.0 * std::f64::consts::PI * f / (fs as f64)).exp();
        let magn: f64 = sections
            .iter()
            .map(|params| {
                let c = biquad::BiquadCoefficients::from_config(fs, params.clone());
                ((c.b0 + c.b1 / z + c.b2 / (z * z)) / (1.0 + c.a1 / z + c.a2 / (z * z))).norm()
            })
            .product();
        20.0 * magn.log10()
    }

    #[test]
    fn bessel_is_3db_down_at_freq() {
        let fs = 48000;
        for order in 1..=20 {
            for freq in [200.0, 1000.0, 2000.0, 10000.0, 20000.0] {
                let lp = biquadcombo::bessel_sections(fs, freq, order, false);
                let hp = biquadcombo::bessel_sections(fs, freq, order, true);
                for section in lp.iter().chain(hp.iter()) {
                    let coeffs = biquad::BiquadCoefficients::from_config(fs, section.clone());
                    assert!(coeffs.is_stable());
                }
                assert!(is_close(cascade_gain(&lp, freq, fs), -3.01, 0.01));
                assert!(is_close(cascade_gain(&hp, freq, fs), -3.01, 0.01));
                // Flat in the passband.
                assert!(is_close(cascade_gain(&lp, freq / 20.0, fs), 0.0, 0.1));
                if freq <= 2000.0 {
                    assert!(is_close(cascade_gain(&hp, freq * 6.0, fs), 0.0, 0.5));
                }
            }
        }
    }

    fn band(freq: f64, gain: f64) -> config::PeqBand {
        config::PeqBand {
            freq: finite!(freq),
            q: finite!(0.7),
            gain: finite!(gain),
        }
    }

    fn npeq(bands: Vec<config::PeqBand>) -> config::BiquadComboParameters {
        config::BiquadComboParameters::NPointPeq { bands }
    }

    #[test]
    fn npeq_band_roles() {
        // First band is a low shelf, last is a high shelf, the rest are peaking.
        let bands = vec![
            band(100.0, 1.0),
            band(400.0, 1.0),
            band(1000.0, 1.0),
            band(8000.0, 1.0),
        ];
        let sections = biquadcombo::npeq_sections(&bands);
        assert!(matches!(
            sections[0],
            config::BiquadParameters::Lowshelf(config::ShelfSteepness::Q { freq, .. }) if freq == 100.0
        ));
        assert!(matches!(
            sections[1],
            config::BiquadParameters::Peaking(config::PeakingWidth::Q { freq, .. }) if freq == 400.0
        ));
        assert!(matches!(
            sections[2],
            config::BiquadParameters::Peaking(config::PeakingWidth::Q { freq, .. }) if freq == 1000.0
        ));
        assert!(matches!(
            sections[3],
            config::BiquadParameters::Highshelf(config::ShelfSteepness::Q { freq, .. }) if freq == 8000.0
        ));
    }

    #[test]
    fn npeq_two_bands_are_both_shelves() {
        let sections = biquadcombo::npeq_sections(&[band(100.0, 1.0), band(8000.0, 1.0)]);
        assert_eq!(sections.len(), 2);
        assert!(matches!(sections[0], config::BiquadParameters::Lowshelf(_)));
        assert!(matches!(
            sections[1],
            config::BiquadParameters::Highshelf(_)
        ));
    }

    #[test]
    fn npeq_section_count() {
        let conf = npeq(vec![
            band(100.0, 1.0),
            band(400.0, -0.5),
            band(1000.0, 1.5),
            band(2500.0, -0.25),
            band(8000.0, 0.5),
        ]);
        assert_eq!(biquadcombo::stages(44100, conf).len(), 5);
    }

    #[test]
    fn npeq_skips_zero_gain_bands() {
        let conf = npeq(vec![
            band(100.0, 0.0),
            band(400.0, -0.5),
            // Below the 0.001 dB threshold, so this one is dropped as well.
            band(1000.0, 0.0005),
            band(8000.0, 0.0),
        ]);
        assert_eq!(biquadcombo::stages(44100, conf).len(), 1);
    }

    #[test]
    fn npeq_zero_gain_band_keeps_the_roles_of_the_others() {
        // Dropping a zero gain band must not promote its neighbour to a shelf.
        let bands = vec![band(100.0, 1.0), band(1000.0, 1.0), band(8000.0, 0.0)];
        let with_zero = biquadcombo::stages(44100, npeq(bands));
        // The same two active bands, but now the peak really is the last band.
        let as_listed = biquadcombo::stages(44100, npeq(vec![band(100.0, 1.0), band(1000.0, 1.0)]));
        assert_eq!(with_zero.len(), 2);
        assert_eq!(as_listed.len(), 2);
        let mut with_zero = biquadcombo::Combo::new("a", 44100, with_zero);
        let mut as_listed = biquadcombo::Combo::new("b", 44100, as_listed);
        let mut wave_a = vec![0.0; 256];
        wave_a[0] = 1.0;
        let mut wave_b = wave_a.clone();
        with_zero.process_waveform(&mut wave_a);
        as_listed.process_waveform(&mut wave_b);
        // In the first the 1 kHz band is peaking, in the second it is a high shelf.
        assert_ne!(wave_a, wave_b);
    }

    #[test]
    fn npeq_all_zero_gain_is_passthrough() {
        let conf = npeq(vec![
            band(100.0, 0.0),
            band(1000.0, -0.0),
            band(8000.0, 0.0),
        ]);
        let built = biquadcombo::stages(44100, conf);
        assert!(built.is_empty());
        let mut combo = biquadcombo::Combo::new("test", 44100, built);
        let mut wave = vec![1.0, 0.5, -0.25, 0.0];
        let expected = wave.clone();
        combo.process_waveform(&mut wave);
        assert_eq!(wave, expected);
    }

    #[test]
    fn npeq_matches_separate_biquads() {
        let fs = 44100;
        let conf = npeq(vec![
            band(125.0, 1.0),
            band(400.0, -0.5),
            band(1000.0, 1.5),
            band(2500.0, -0.25),
            band(8000.0, 0.5),
        ]);
        let mut combo = biquadcombo::Combo::new("test", fs, biquadcombo::stages(fs, conf));
        // The same equalizer, spelled out as separate biquads in the same order.
        let separate = [
            config::BiquadParameters::Lowshelf(config::ShelfSteepness::Q {
                freq: finite!(125.0),
                q: finite!(0.7),
                gain: finite!(1.0),
            }),
            config::BiquadParameters::Peaking(config::PeakingWidth::Q {
                freq: finite!(400.0),
                q: finite!(0.7),
                gain: finite!(-0.5),
            }),
            config::BiquadParameters::Peaking(config::PeakingWidth::Q {
                freq: finite!(1000.0),
                q: finite!(0.7),
                gain: finite!(1.5),
            }),
            config::BiquadParameters::Peaking(config::PeakingWidth::Q {
                freq: finite!(2500.0),
                q: finite!(0.7),
                gain: finite!(-0.25),
            }),
            config::BiquadParameters::Highshelf(config::ShelfSteepness::Q {
                freq: finite!(8000.0),
                q: finite!(0.7),
                gain: finite!(0.5),
            }),
        ];
        // An impulse, so the two are compared over their full responses.
        let mut wave_combo = vec![0.0; 1024];
        wave_combo[0] = 1.0;
        let mut wave_separate = wave_combo.clone();
        combo.process_waveform(&mut wave_combo);
        for params in separate {
            let coeffs = biquad::BiquadCoefficients::from_config(fs, params);
            let mut filt = biquad::Biquad::new("", fs, coeffs);
            filt.process_waveform(&mut wave_separate);
        }
        assert_eq!(wave_combo, wave_separate);
    }

    #[test]
    fn check_npeq_band_count() {
        let fs = 44100;
        assert!(biquadcombo::validate_config(fs, &npeq(vec![])).is_err());
        assert!(biquadcombo::validate_config(fs, &npeq(vec![band(1000.0, 1.0)])).is_err());
        let two = npeq(vec![band(100.0, 1.0), band(8000.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &two).is_ok());
    }

    #[test]
    fn check_npeq_frequency_order() {
        let fs = 44100;
        let rising = npeq(vec![
            band(100.0, 1.0),
            band(400.0, 1.0),
            band(1000.0, 1.0),
            band(8000.0, 1.0),
        ]);
        assert!(biquadcombo::validate_config(fs, &rising).is_ok());
        // Equal frequencies are allowed, the list only has to not decrease.
        let equal = npeq(vec![band(400.0, 1.0), band(400.0, 1.0), band(400.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &equal).is_ok());
        let falling = npeq(vec![band(100.0, 1.0), band(2000.0, 1.0), band(500.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &falling).is_err());
        let shelves_swapped = npeq(vec![band(8000.0, 1.0), band(100.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &shelves_swapped).is_err());
    }

    #[test]
    fn check_npeq_bands() {
        let fs = 44100;
        // Bands are checked even when their gain is zero and they get skipped.
        let bad_freq = npeq(vec![band(-5.0, 0.0), band(8000.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &bad_freq).is_err());
        let bad_q = npeq(vec![
            band(100.0, 1.0),
            config::PeqBand {
                freq: finite!(1000.0),
                q: finite!(0.0),
                gain: finite!(1.0),
            },
            band(8000.0, 1.0),
        ]);
        assert!(biquadcombo::validate_config(fs, &bad_q).is_err());
        let above_nyquist = npeq(vec![band(100.0, 1.0), band(30000.0, 1.0)]);
        assert!(biquadcombo::validate_config(fs, &above_nyquist).is_err());
    }
}
