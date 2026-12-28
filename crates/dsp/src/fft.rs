//! A radix-2 fast Fourier transform (Cooley and Tukey, 1965): the iterative, in-place form over
//! split real and imaginary halves. The bit reversal and the twiddle factors are worked out once,
//! so a transform allocates nothing.

use std::f64::consts::TAU;

pub struct Fft {
    /// Where each point goes in the bit-reversed order.
    swap: Vec<usize>,
    /// The cosine and sine of `TAU * k / size` over the first half turn.
    turn: Vec<(f32, f32)>,
}

impl Fft {
    /// For transforms of `size` points, rounded up to a power of two (at least 2).
    pub fn new(size: usize) -> Self {
        let n = size.clamp(2, 1 << 24).next_power_of_two();
        let shift = usize::BITS - n.trailing_zeros();
        Fft {
            swap: (0..n).map(|i| i.reverse_bits() >> shift).collect(),
            turn: (0..n / 2).map(|k| (TAU * k as f64 / n as f64).sin_cos()).map(|(sin, cos)| (cos as f32, sin as f32)).collect(),
        }
    }

    pub fn size(&self) -> usize {
        self.swap.len()
    }

    /// Time to frequency, unscaled. Slices shorter than [`Fft::size`] are left as they are; of
    /// longer ones the first `size` points are transformed.
    pub fn forward(&self, re: &mut [f32], im: &mut [f32]) {
        self.run(re, im, -1.0);
    }

    /// Frequency to time, scaled so that it undoes [`Fft::forward`].
    pub fn inverse(&self, re: &mut [f32], im: &mut [f32]) {
        let n = self.size();
        let scale = 1.0 / n as f32;
        if self.run(re, im, 1.0) {
            for x in re.iter_mut().take(n).chain(im.iter_mut().take(n)) {
                *x *= scale;
            }
        }
    }

    /// `sign` is the direction the twiddle factors turn. Whether there was enough to transform.
    fn run(&self, re: &mut [f32], im: &mut [f32], sign: f32) -> bool {
        let n = self.size();
        let (Some(re), Some(im)) = (re.get_mut(..n), im.get_mut(..n)) else { return false };
        for (i, &j) in self.swap.iter().enumerate().filter(|(i, j)| i < *j) {
            re.swap(i, j);
            im.swap(i, j);
        }
        let mut half = 1;
        while half < n {
            // Butterflies between the two halves of every run of `2 * half` points.
            let stride = n / (2 * half);
            for (re, im) in re.chunks_exact_mut(2 * half).zip(im.chunks_exact_mut(2 * half)) {
                let ((re_a, re_b), (im_a, im_b)) = (re.split_at_mut(half), im.split_at_mut(half));
                let pairs = re_a.iter_mut().zip(re_b).zip(im_a.iter_mut().zip(im_b));
                for (((re_a, re_b), (im_a, im_b)), (cos, sin)) in pairs.zip(self.turn.iter().step_by(stride)) {
                    let sin = sin * sign;
                    let (re_t, im_t) = (*re_b * cos - *im_b * sin, *re_b * sin + *im_b * cos);
                    (*re_b, *im_b) = (*re_a - re_t, *im_a - im_t);
                    *re_a += re_t;
                    *im_a += im_t;
                }
            }
            half *= 2;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Noise;

    /// The discrete Fourier transform as its definition has it, in double precision.
    fn dft(re: &[f32], im: &[f32]) -> Vec<(f64, f64)> {
        let n = re.len();
        (0..n)
            .map(|k| {
                re.iter().zip(im).enumerate().fold((0.0, 0.0), |(sum_re, sum_im), (i, (a, b))| {
                    let (sin, cos) = (-TAU * (k * i % n) as f64 / n as f64).sin_cos();
                    (sum_re + f64::from(*a) * cos - f64::from(*b) * sin, sum_im + f64::from(*a) * sin + f64::from(*b) * cos)
                })
            })
            .collect()
    }

    #[test]
    fn the_fast_transform_matches_the_definition_and_its_inverse_undoes_it() {
        let mut noise = Noise::default();
        for size in [2, 4, 64, 1024] {
            let fft = Fft::new(size);
            let (re, im): (Vec<f32>, Vec<f32>) = (0..size).map(|_| (noise.next(), noise.next())).unzip();
            let (mut a, mut b) = (re.clone(), im.clone());
            fft.forward(&mut a, &mut b);
            let apart = dft(&re, &im).iter().zip(a.iter().zip(&b)).map(|((x, y), (a, b))| (x - f64::from(*a)).hypot(y - f64::from(*b))).fold(0.0, f64::max);
            assert!(apart < 1e-3 * (size as f64).sqrt(), "{size} points: {apart}");
            fft.inverse(&mut a, &mut b);
            assert!(a.iter().zip(&re).chain(b.iter().zip(&im)).all(|(x, y)| (x - y).abs() < 1e-4), "{size} points come back");
        }
    }

    #[test]
    fn inverse_scales_only_the_transformed_prefix_of_each_buffer() {
        let fft = Fft::new(4);
        let mut re = [1., 2., 3., 4., 80., 90.];
        let mut im = [5., 6., 7., 8., 60.];
        let (original_re, original_im) = (re, im);
        fft.forward(&mut re, &mut im);
        fft.inverse(&mut re, &mut im);

        let n = fft.size();
        assert_eq!(&re[n..], &original_re[n..]);
        assert_eq!(&im[n..], &original_im[n..]);
        for (samples, original) in [(&re[..n], &original_re[..n]), (&im[..n], &original_im[..n])] {
            assert!(samples.iter().zip(original).all(|(a, b)| (a - b).abs() < 1e-5));
        }
    }

    #[test]
    fn a_sine_lands_in_its_bin_and_odd_sizes_and_short_slices_are_safe() {
        let fft = Fft::new(256);
        let (mut re, mut im): (Vec<f32>, Vec<f32>) = (0..256).map(|i| ((std::f32::consts::TAU * 5.0 * i as f32 / 256.0).cos(), 0.0)).unzip();
        fft.forward(&mut re, &mut im);
        let level = |k: usize| re[k].hypot(im[k]);
        assert!((level(5) - 128.0).abs() < 0.01 && (level(251) - 128.0).abs() < 0.01 && level(4) < 0.01 && level(6) < 0.01);

        assert_eq!([Fft::new(0).size(), Fft::new(3).size(), Fft::new(1000).size()], [2, 4, 1024]);
        let (mut short, mut other) = ([1.0f32; 100], [0.0f32; 300]);
        fft.forward(&mut short, &mut other);
        fft.inverse(&mut short, &mut other);
        assert!(short == [1.0; 100] && other == [0.0; 300], "too short to transform: untouched");
    }
}
