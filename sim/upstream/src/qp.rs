//! A small dense quadratic program solver, for the dispatch plans (see
//! `mpc`).
//!
//! It finds the `x` that minimizes `x'Px / 2 + q'x` subject to
//! `l <= Ax <= u`, with `P` symmetric positive semidefinite. The method is
//! the alternating direction method of multipliers as OSQP applies it
//! (Stellato et al., 2020; Boyd et al., 2011): each iteration solves one
//! linear system whose matrix, `P + sigma I + rho A'A`, stays the same until
//! `rho` changes, so it is factored once (Cholesky) and reused. `rho` adapts
//! to the balance of the two residuals, as OSQP's does, and the matrix is
//! factored again when it moves far.
//!
//! The problems here are small (tens of variables) and dense, so the solver
//! is plain dense linear algebra: no sparse storage, no scaling beyond what
//! the caller does, no infeasibility detection. A problem it can't solve to
//! the tolerance within the iteration limit still returns its last iterate,
//! marked unconverged; `mpc` never relies on the solver for feasibility,
//! and holds whatever comes back to its constraints itself.

/// A problem: minimize `x'Px / 2 + q'x` subject to `l <= Ax <= u`.
#[derive(Clone, Debug)]
pub struct Problem {
    /// n by n, row-major, symmetric positive semidefinite.
    pub p: Vec<f64>,
    /// n entries.
    pub q: Vec<f64>,
    /// m by n, row-major.
    pub a: Vec<f64>,
    /// m entries each, with `l[i] <= u[i]`.
    pub l: Vec<f64>,
    pub u: Vec<f64>,
}

/// What the solver found.
#[derive(Clone, Debug)]
pub struct Solution {
    pub x: Vec<f64>,
    /// Whether both residuals met the tolerance.
    pub converged: bool,
    pub iterations: u32,
}

/// The solver's settings: OSQP's defaults, apart from the tolerances, which
/// suit problems scaled to about 1.
#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub sigma: f64,
    pub rho: f64,
    pub alpha: f64,
    pub eps_abs: f64,
    pub eps_rel: f64,
    pub max_iterations: u32,
    /// How many iterations between checks of the residuals and of `rho`.
    pub check_every: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            sigma: 1e-6,
            rho: 0.1,
            alpha: 1.6,
            eps_abs: 1e-6,
            eps_rel: 1e-6,
            max_iterations: 10_000,
            check_every: 25,
        }
    }
}

impl Problem {
    fn n(&self) -> usize {
        self.q.len()
    }

    fn m(&self) -> usize {
        self.l.len()
    }

    /// Checks the shapes and the bounds, so a mistake in building a problem
    /// shows at once rather than as a wrong answer.
    fn check(&self) {
        let (n, m) = (self.n(), self.m());
        assert_eq!(self.p.len(), n * n, "P is n by n");
        assert_eq!(self.a.len(), m * n, "A is m by n");
        assert_eq!(self.u.len(), m, "u has m entries");
        for (l, u) in self.l.iter().zip(&self.u) {
            assert!(l <= u, "a lower bound above its upper bound: {l} > {u}");
        }
    }
}

/// Solves `problem` from `x = 0`.
pub fn solve(problem: &Problem, settings: &Settings) -> Solution {
    problem.check();
    let (n, m) = (problem.n(), problem.m());
    let a = |i: usize, j: usize| problem.a[i * n + j];
    let mut rho = settings.rho;
    let mut factor = factorize(problem, settings.sigma, rho);

    let mut x = vec![0.0; n];
    let mut z = vec![0.0; m];
    let mut y = vec![0.0; m];
    let mut rhs = vec![0.0; n];
    let mut z_tilde = vec![0.0; m];
    let mut iterations = 0;
    let mut converged = false;
    while iterations < settings.max_iterations {
        iterations += 1;
        // The linear system: (P + sigma I + rho A'A) x~ = sigma x - q + A'(rho z - y).
        for j in 0..n {
            let mut sum = settings.sigma * x[j] - problem.q[j];
            for i in 0..m {
                sum += a(i, j) * (rho * z[i] - y[i]);
            }
            rhs[j] = sum;
        }
        let x_tilde = factor.solve(&rhs);
        for (i, z) in z_tilde.iter_mut().enumerate() {
            *z = (0..n).map(|j| a(i, j) * x_tilde[j]).sum();
        }
        // Over-relaxed updates of x, z and y.
        for j in 0..n {
            x[j] = settings.alpha * x_tilde[j] + (1.0 - settings.alpha) * x[j];
        }
        for i in 0..m {
            let relaxed = settings.alpha * z_tilde[i] + (1.0 - settings.alpha) * z[i];
            let z_next = (relaxed + y[i] / rho).clamp(problem.l[i], problem.u[i]);
            y[i] += rho * (relaxed - z_next);
            z[i] = z_next;
        }

        if iterations % settings.check_every != 0 {
            continue;
        }
        let r = residuals(problem, &x, &z, &y);
        let eps_primal = settings.eps_abs + settings.eps_rel * r.ax.max(r.z);
        let eps_dual =
            settings.eps_abs + settings.eps_rel * r.px.max(r.aty).max(norm_inf(&problem.q));
        if r.primal <= eps_primal && r.dual <= eps_dual {
            converged = true;
            break;
        }
        // OSQP's rule for rho: the square root of the ratio of the scaled
        // residuals, and a new factorization only when it moves by more than
        // a factor of five.
        let primal = r.primal / r.ax.max(r.z).max(f64::MIN_POSITIVE);
        let dual = r.dual
            / r.px
                .max(r.aty)
                .max(norm_inf(&problem.q))
                .max(f64::MIN_POSITIVE);
        if dual > 0.0 {
            let proposed = (rho * (primal / dual).sqrt()).clamp(1e-6, 1e6);
            if proposed > 5.0 * rho || proposed < rho / 5.0 {
                rho = proposed;
                factor = factorize(problem, settings.sigma, rho);
            }
        }
    }
    Solution {
        x,
        converged,
        iterations,
    }
}

/// The residuals of an iterate, and the norms they are measured against.
struct Residuals {
    primal: f64,
    dual: f64,
    ax: f64,
    z: f64,
    px: f64,
    aty: f64,
}

fn residuals(problem: &Problem, x: &[f64], z: &[f64], y: &[f64]) -> Residuals {
    let (n, m) = (problem.n(), problem.m());
    let ax: Vec<f64> = (0..m)
        .map(|i| (0..n).map(|j| problem.a[i * n + j] * x[j]).sum())
        .collect();
    let px: Vec<f64> = (0..n)
        .map(|i| (0..n).map(|j| problem.p[i * n + j] * x[j]).sum())
        .collect();
    let aty: Vec<f64> = (0..n)
        .map(|j| (0..m).map(|i| problem.a[i * n + j] * y[i]).sum())
        .collect();
    let primal = ax
        .iter()
        .zip(z)
        .map(|(ax, z)| (ax - z).abs())
        .fold(0.0, f64::max);
    let dual = (0..n)
        .map(|j| (px[j] + problem.q[j] + aty[j]).abs())
        .fold(0.0, f64::max);
    Residuals {
        primal,
        dual,
        ax: norm_inf(&ax),
        z: norm_inf(z),
        px: norm_inf(&px),
        aty: norm_inf(&aty),
    }
}

fn norm_inf(v: &[f64]) -> f64 {
    v.iter().map(|v| v.abs()).fold(0.0, f64::max)
}

/// `P + sigma I + rho A'A`, factored.
fn factorize(problem: &Problem, sigma: f64, rho: f64) -> Cholesky {
    let (n, m) = (problem.n(), problem.m());
    let mut k = problem.p.clone();
    for j in 0..n {
        k[j * n + j] += sigma;
    }
    for i in 0..m {
        let row = &problem.a[i * n..(i + 1) * n];
        for r in 0..n {
            if row[r] == 0.0 {
                continue;
            }
            for c in 0..n {
                k[r * n + c] += rho * row[r] * row[c];
            }
        }
    }
    Cholesky::new(k, n)
}

/// The lower triangle `L` of a symmetric positive definite matrix `LL'`.
struct Cholesky {
    l: Vec<f64>,
    n: usize,
}

impl Cholesky {
    /// Factors `k`, n by n. It is positive definite by construction (`P` is
    /// semidefinite and `sigma` is positive), so a pivot that isn't positive
    /// can only be rounding, and is held just above 0.
    fn new(mut k: Vec<f64>, n: usize) -> Self {
        for j in 0..n {
            let mut diagonal = k[j * n + j];
            for p in 0..j {
                diagonal -= k[j * n + p] * k[j * n + p];
            }
            let diagonal = diagonal.max(1e-12).sqrt();
            k[j * n + j] = diagonal;
            for i in j + 1..n {
                let mut sum = k[i * n + j];
                for p in 0..j {
                    sum -= k[i * n + p] * k[j * n + p];
                }
                k[i * n + j] = sum / diagonal;
            }
        }
        Self { l: k, n }
    }

    /// Solves `LL'x = b`.
    fn solve(&self, b: &[f64]) -> Vec<f64> {
        let n = self.n;
        let l = |i: usize, j: usize| self.l[i * n + j];
        let mut x = b.to_vec();
        for i in 0..n {
            for p in 0..i {
                x[i] -= l(i, p) * x[p];
            }
            x[i] /= l(i, i);
        }
        for i in (0..n).rev() {
            for p in i + 1..n {
                x[i] -= l(p, i) * x[p];
            }
            x[i] /= l(i, i);
        }
        x
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn identity(n: usize) -> Vec<f64> {
        let mut m = vec![0.0; n * n];
        for i in 0..n {
            m[i * n + i] = 1.0;
        }
        m
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn the_factorization_solves_a_known_system() {
        // [4 2; 2 3] x = [2; 1] has x = [0.5, 0].
        let factor = Cholesky::new(vec![4.0, 2.0, 2.0, 3.0], 2);
        let x = factor.solve(&[2.0, 1.0]);
        assert!(close(x[0], 0.5) && close(x[1], 0.0), "{x:?}");
    }

    #[test]
    fn with_loose_bounds_it_finds_the_unconstrained_minimum() {
        // Minimize (x0 - 1)^2 + (x1 + 2)^2: P = 2I, q = (-2, 4).
        let problem = Problem {
            p: vec![2.0, 0.0, 0.0, 2.0],
            q: vec![-2.0, 4.0],
            a: identity(2),
            l: vec![-10.0, -10.0],
            u: vec![10.0, 10.0],
        };
        let solution = solve(&problem, &Settings::default());
        assert!(solution.converged);
        assert!(
            close(solution.x[0], 1.0) && close(solution.x[1], -2.0),
            "{:?}",
            solution.x
        );
    }

    #[test]
    fn a_box_holds_the_minimum_to_its_edge() {
        let problem = Problem {
            p: vec![2.0, 0.0, 0.0, 2.0],
            q: vec![-2.0, 4.0],
            a: identity(2),
            l: vec![-0.5, -0.5],
            u: vec![0.5, 0.5],
        };
        let solution = solve(&problem, &Settings::default());
        assert!(solution.converged);
        assert!(
            close(solution.x[0], 0.5) && close(solution.x[1], -0.5),
            "{:?}",
            solution.x
        );
    }

    #[test]
    fn an_equality_row_is_met() {
        // Minimize x0^2 + x1^2 with x0 + x1 = 1: both 0.5.
        let problem = Problem {
            p: vec![2.0, 0.0, 0.0, 2.0],
            q: vec![0.0, 0.0],
            a: vec![1.0, 1.0],
            l: vec![1.0],
            u: vec![1.0],
        };
        let solution = solve(&problem, &Settings::default());
        assert!(solution.converged);
        assert!(
            close(solution.x[0], 0.5) && close(solution.x[1], 0.5),
            "{:?}",
            solution.x
        );
    }

    #[test]
    fn a_linear_program_with_no_curvature_still_lands_on_its_vertex() {
        // Minimize -x0 - x1 with x0 + 2 x1 <= 2 and the box [0, 1]: (1, 0.5).
        let problem = Problem {
            p: vec![0.0; 4],
            q: vec![-1.0, -1.0],
            a: vec![1.0, 0.0, 0.0, 1.0, 1.0, 2.0],
            l: vec![0.0, 0.0, -100.0],
            u: vec![1.0, 1.0, 2.0],
        };
        let solution = solve(&problem, &Settings::default());
        assert!(solution.converged);
        assert!(
            close(solution.x[0], 1.0) && close(solution.x[1], 0.5),
            "{:?}",
            solution.x
        );
    }

    #[test]
    #[should_panic(expected = "a lower bound above its upper bound")]
    fn crossed_bounds_are_a_mistake_in_the_problem() {
        let problem = Problem {
            p: vec![1.0],
            q: vec![0.0],
            a: vec![1.0],
            l: vec![1.0],
            u: vec![0.0],
        };
        solve(&problem, &Settings::default());
    }

    proptest! {
        /// A separable problem in a box has a known answer: each target held
        /// to its interval. The solver gets it whatever the weights.
        #[test]
        fn a_separable_problem_in_a_box_is_each_target_clamped(
            targets in prop::collection::vec(-3.0f64..3.0, 1..12),
            weights in prop::collection::vec(0.1f64..10.0, 12),
            half_widths in prop::collection::vec(0.05f64..2.0, 12),
        ) {
            let n = targets.len();
            let mut p = vec![0.0; n * n];
            let mut q = vec![0.0; n];
            for i in 0..n {
                p[i * n + i] = 2.0 * weights[i];
                q[i] = -2.0 * weights[i] * targets[i];
            }
            let problem = Problem {
                p,
                q,
                a: identity(n),
                l: half_widths[..n].iter().map(|w| -w).collect(),
                u: half_widths[..n].to_vec(),
            };
            let solution = solve(&problem, &Settings::default());
            prop_assert!(solution.converged);
            for i in 0..n {
                let want = targets[i].clamp(-half_widths[i], half_widths[i]);
                prop_assert!((solution.x[i] - want).abs() < 1e-3, "{i}: {} vs {want}", solution.x[i]);
            }
        }

        /// With one coupling row, the answer is no worse than any point on a
        /// grid of feasible points, and itself feasible to the tolerance.
        #[test]
        fn a_coupled_problem_beats_every_feasible_grid_point(
            t0 in -2.0f64..2.0, t1 in -2.0f64..2.0, cross in -0.9f64..0.9,
            cap in -1.0f64..2.0,
        ) {
            // P = 2 [1 c; c 1] is positive definite for |c| < 1.
            let problem = Problem {
                p: vec![2.0, 2.0 * cross, 2.0 * cross, 2.0],
                q: vec![-2.0 * t0, -2.0 * t1],
                a: vec![1.0, 0.0, 0.0, 1.0, 1.0, 1.0],
                l: vec![-1.0, -1.0, -10.0],
                u: vec![1.0, 1.0, cap],
            };
            let cost = |x0: f64, x1: f64| {
                x0 * x0 + x1 * x1 + 2.0 * cross * x0 * x1 - 2.0 * t0 * x0 - 2.0 * t1 * x1
            };
            let solution = solve(&problem, &Settings::default());
            prop_assert!(solution.converged);
            let (x0, x1) = (solution.x[0], solution.x[1]);
            prop_assert!(x0.abs() <= 1.0 + 1e-4 && x1.abs() <= 1.0 + 1e-4 && x0 + x1 <= cap + 1e-4);
            let best = cost(x0, x1);
            for i in 0..=40 {
                for j in 0..=40 {
                    let (g0, g1) = (-1.0 + f64::from(i) / 20.0, -1.0 + f64::from(j) / 20.0);
                    if g0 + g1 <= cap {
                        prop_assert!(best <= cost(g0, g1) + 1e-4, "({x0}, {x1}) worse than ({g0}, {g1})");
                    }
                }
            }
        }
    }
}
