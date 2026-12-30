//! The shared core limit of `loadgate slices watch`: split a number of
//! cores across sibling slices by their smoothed recent use, and turn the
//! shares into as few quota changes as keep the limit. Pure functions; the
//! caller reads the slices and applies the changes.

use super::builds::work_slice;
use super::{matches, Slice};
use crate::config::AgentSlices;
use std::collections::BTreeMap;
use std::time::Instant;

/// The ceiling for `name`: the lowest `slice_max_cores` entry whose pattern
/// matches it, else the shared limit.
pub fn ceiling(settings: &AgentSlices, limit: f64, name: &str) -> f64 {
    settings
        .slice_max_cores
        .iter()
        .filter(|(pattern, _)| matches(pattern, name))
        .map(|(_, cores)| *cores)
        .fold(limit, f64::min)
}

/// The share `name` always keeps: builds have a larger one, since a
/// reservation must not stop them.
fn floor(settings: &AgentSlices, name: &str) -> f64 {
    let builds = settings.builds_slice.as_ref().is_some_and(|parent| work_slice(parent) == name);
    if builds { settings.builds_min_cores } else { settings.min_cores }
}

/// Split `limit` cores across slices. `demands[i]` is what slice i asks for
/// (None: unknown, as for a slice seen for the first time) and `ceilings[i]`
/// its own cap. Every slice gets at least its floor or its ceiling, whichever
/// is lower (all floors shrink alike when they do not fit); the shares never
/// add up to more than `limit`; cores nobody is asking for are spread over
/// the slices that can still take them, so a busy slice is not held at its
/// demand.
pub fn allocate(limit: f64, floors: &[f64], demands: &[Option<f64>], ceilings: &[f64]) -> Vec<f64> {
    let count = demands.len();
    if count == 0 {
        return Vec::new();
    }
    let fit = (limit / floors.iter().sum::<f64>()).min(1.0);
    let caps: Vec<f64> = ceilings.iter().map(|cap| cap.min(limit).max(0.0)).collect();
    let mut shares: Vec<f64> = caps.iter().zip(floors).map(|(cap, floor)| (floor * fit).min(*cap)).collect();
    let wants: Vec<f64> = demands
        .iter()
        .zip(&caps)
        .map(|(demand, cap)| demand.unwrap_or(f64::INFINITY).min(*cap))
        .collect();
    // Fill toward each demand first, then toward each ceiling.
    for targets in [wants, caps] {
        loop {
            let spare = limit - shares.iter().sum::<f64>();
            let open: Vec<usize> = (0..count)
                .filter(|&i| targets[i] - shares[i] > 1e-9)
                .collect();
            if spare <= 1e-9 || open.is_empty() {
                break;
            }
            let each = spare / open.len() as f64;
            for i in open {
                shares[i] = (shares[i] + each).min(targets[i]);
            }
        }
    }
    shares
}

/// A quota changes only by at least this many cores, or this share of the
/// current quota when that is larger, so small swings in use do not turn
/// into a `systemctl` call every round.
const STEP_CORES: f64 = 1.0;
const STEP_FRACTION: f64 = 0.1;

/// How much of each new reading goes into the smoothed use rate; the rest
/// is the earlier smoothed rate. With rounds 3 s apart, a third gives a few
/// rounds of memory.
const SMOOTHING: f64 = 1.0 / 3.0;

/// A share in cores as a quota: whole percents, rounded down, at least 1%.
fn rounded(cores: f64) -> f64 {
    (cores * 100.0).floor().max(1.0) / 100.0
}

/// Whether moving a quota from `current` to `next` is a big enough step.
fn worth_changing(current: f64, next: f64) -> bool {
    (next - current).abs() >= STEP_CORES.max(STEP_FRACTION * current) - 1e-9
}

/// Recent use, in cores, per slice: the rate since the last round, smoothed
/// over earlier rounds so one busy or idle round does not move the quotas.
#[derive(Debug, Default)]
pub struct Meter {
    last: BTreeMap<String, (u64, Instant, Option<f64>)>,
}

impl Meter {
    pub fn sample(&mut self, slices: &[Slice], now: Instant) -> Vec<Option<f64>> {
        let rates: Vec<Option<f64>> = slices
            .iter()
            .map(|slice| {
                let usage = slice.usage_usec?;
                let (before, then, smoothed) = self.last.get(&slice.name)?;
                let seconds = now.duration_since(*then).as_secs_f64();
                if seconds <= 0.0 {
                    return *smoothed;
                }
                let rate = usage.saturating_sub(*before) as f64 / 1e6 / seconds;
                Some(match smoothed {
                    Some(earlier) => earlier + SMOOTHING * (rate - earlier),
                    None => rate,
                })
            })
            .collect();
        self.last = slices
            .iter()
            .zip(&rates)
            .filter_map(|(slice, rate)| Some((slice.name.clone(), (slice.usage_usec?, now, *rate))))
            .collect();
        rates
    }
}

/// What a slice asks for: its recent use with room to grow by half and one
/// core, so a slice that wants more reaches it within a few rounds.
fn demand(rate: Option<f64>) -> Option<f64> {
    rate.map(|cores| cores * 1.5 + 1.0)
}

/// The quota changes that keep the shared limit, decreases first, so that
/// at no moment do the quotas add up to more than the limit. A quota moves
/// only by a big enough step (see `STEP_CORES`), except that a slice with no
/// quota or one above its ceiling is always set, and smaller decreases are
/// made too, largest first, when an increase would otherwise take the sum
/// over the limit, and smaller increases, largest first, while a whole step
/// of the limit would otherwise stay unused (as after the limit is raised).
pub fn plan_limit(
    settings: &AgentSlices,
    limit: f64,
    slices: &[Slice],
    rates: &[Option<f64>],
) -> Vec<(String, f64)> {
    let demands: Vec<Option<f64>> = rates.iter().map(|rate| demand(*rate)).collect();
    let ceilings: Vec<f64> = slices
        .iter()
        .map(|slice| ceiling(settings, limit, &slice.name))
        .collect();
    let floors: Vec<f64> = slices.iter().map(|slice| floor(settings, &slice.name)).collect();
    let targets: Vec<f64> = allocate(limit, &floors, &demands, &ceilings)
        .into_iter()
        .map(rounded)
        .collect();
    let mut next: Vec<Option<f64>> = slices
        .iter()
        .zip(&targets)
        .zip(&ceilings)
        .map(|((slice, target), cap)| match slice.quota_cores {
            Some(current) if current <= cap + 0.005 && !worth_changing(current, *target) => None,
            _ => Some(*target),
        })
        .collect();
    let after = |next: &[Option<f64>]| -> f64 {
        slices
            .iter()
            .zip(next)
            .map(|(slice, planned)| planned.or(slice.quota_cores).unwrap_or(0.0))
            .sum()
    };
    let mut held: Vec<usize> = (0..slices.len())
        .filter(|&i| next[i].is_none() && slices[i].quota_cores.is_some_and(|c| c > targets[i]))
        .collect();
    held.sort_by(|&a, &b| {
        let drop = |i: usize| slices[i].quota_cores.unwrap_or(0.0) - targets[i];
        drop(b).total_cmp(&drop(a))
    });
    for i in held {
        if after(&next) <= limit + 1e-9 {
            break;
        }
        next[i] = Some(targets[i]);
    }
    let mut waiting: Vec<usize> = (0..slices.len())
        .filter(|&i| next[i].is_none() && slices[i].quota_cores.is_some_and(|c| c < targets[i]))
        .collect();
    let rise = |i: usize| targets[i] - slices[i].quota_cores.unwrap_or(0.0);
    waiting.sort_by(|&a, &b| rise(b).total_cmp(&rise(a)));
    for i in waiting {
        let unused = limit - after(&next);
        if unused < STEP_CORES {
            break;
        }
        if rise(i) <= unused {
            next[i] = Some(targets[i]);
        }
    }
    let mut planned: Vec<(bool, String, f64)> = slices
        .iter()
        .zip(next)
        .filter_map(|(slice, planned)| {
            let cores = planned?;
            if slice
                .quota_cores
                .is_some_and(|current| (current - cores).abs() < 0.005)
            {
                return None;
            }
            let increase = slice.quota_cores.is_none_or(|current| cores > current);
            Some((increase, slice.name.clone(), cores))
        })
        .collect();
    planned.sort_by_key(|(increase, _, _)| *increase);
    planned
        .into_iter()
        .map(|(_, name, cores)| (name, cores))
        .collect()
}

/// Whether `cores` can be reserved out of `limit` while the slices `others`
/// keep their floors, and builds theirs even before the first one starts.
/// The error says how much could be.
pub fn room_for(settings: &AgentSlices, limit: f64, cores: f64, others: &[Slice]) -> Result<(), String> {
    let builds = settings.builds_slice.as_ref().map(|parent| work_slice(parent));
    let agents = others.iter().filter(|slice| Some(&slice.name) != builds.as_ref()).count();
    let for_builds = if builds.is_some() { settings.builds_min_cores } else { 0.0 };
    let needed = agents as f64 * settings.min_cores + for_builds;
    if cores + needed <= limit + 1e-9 {
        return Ok(());
    }
    let most = ((limit - needed) * 100.0).floor().max(0.0) / 100.0;
    let and_builds = if builds.is_some() { format!(" and builds {for_builds} (builds.min_cores)") } else { String::new() };
    Err(format!(
        "{cores} cores cannot be reserved: {agents} other agent slice{} need {} each (agent_slices.min_cores){and_builds} \
         out of {limit}, so at most {most} can be reserved now",
        if agents == 1 { "" } else { "s" },
        settings.min_cores,
    ))
}

/// The quota changes for one round with `cores` reserved for the slice
/// `reserved`: the other slices share `limit - cores` as `plan_limit` does,
/// and the reserved slice is set to exactly `cores`, after every change to
/// the others, so the quotas never add up to more than `limit`. The
/// reserved slice need not exist yet. Errors when the others cannot all
/// keep `min_cores`.
pub fn plan_reserved(
    settings: &AgentSlices,
    limit: f64,
    reserved: &str,
    cores: f64,
    slices: &[Slice],
    rates: &[Option<f64>],
) -> Result<Vec<(String, f64)>, String> {
    let (others, other_rates): (Vec<Slice>, Vec<Option<f64>>) = slices
        .iter()
        .zip(rates)
        .filter(|(slice, _)| slice.name != reserved)
        .map(|(slice, rate)| (slice.clone(), *rate))
        .unzip();
    room_for(settings, limit, cores, &others)?;
    let mut plan = plan_limit(settings, limit - cores, &others, &other_rates);
    let current = slices
        .iter()
        .find(|slice| slice.name == reserved)
        .and_then(|slice| slice.quota_cores);
    if current.is_none_or(|quota| (quota - cores).abs() >= 0.005) {
        plan.push((reserved.to_string(), cores));
    }
    Ok(plan)
}

/// Whether the quotas read back from the slices are those of the
/// reservation: the reserved slice at `cores` and the others, each with a
/// quota, adding up to no more than `limit - cores`.
pub fn reservation_in_force(limit: f64, reserved: &str, cores: f64, slices: &[Slice]) -> bool {
    let mut others = 0.0;
    let mut reserved_quota = None;
    for slice in slices {
        match (slice.name == reserved, slice.quota_cores) {
            (true, quota) => reserved_quota = quota,
            (false, Some(quota)) => others += quota,
            (false, None) => return false,
        }
    }
    reserved_quota.is_some_and(|quota| (quota - cores).abs() < 0.005) && others <= limit - cores + 0.005
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_reservation_lowers_the_others_first_and_never_breaks_the_limit() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        let slices = [
            quota_slice("agents.slice", Some(2.0)),
            quota_slice("ide_a.slice", Some(5.0)),
            quota_slice("ide_d.slice", Some(5.0)),
        ];
        let rates = [Some(0.5), Some(9.0), Some(9.0)];
        let plan = plan_reserved(&settings, 12.0, "t_res_7.slice", 4.0, &slices, &rates).unwrap();
        assert_eq!(plan.last(), Some(&("t_res_7.slice".to_string(), 4.0)), "{plan:?}");
        let mut quotas: BTreeMap<String, f64> =
            slices.iter().map(|s| (s.name.clone(), s.quota_cores.unwrap())).collect();
        for (name, cores) in &plan {
            quotas.insert(name.clone(), *cores);
            assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{plan:?}");
        }
        let others: f64 = quotas.iter().filter(|(n, _)| !n.starts_with("t_res")).map(|(_, c)| c).sum();
        assert!(others <= 8.0 + 1e-9, "{quotas:?}");
        assert!(quotas.values().all(|cores| *cores >= 1.0 - 1e-9), "{quotas:?}");
        // Read back, the quotas are the reservation's.
        let after: Vec<Slice> = quotas.iter().map(|(n, c)| quota_slice(n, Some(*c))).collect();
        assert!(reservation_in_force(12.0, "t_res_7.slice", 4.0, &after));
        assert!(!reservation_in_force(12.0, "t_res_7.slice", 4.0, &slices), "nothing reserved yet");
    }

    #[test]
    fn a_raised_limit_reaches_many_busy_slices_though_each_gains_less_than_a_step() {
        let settings = AgentSlices::default();
        let mut slices: Vec<Slice> = (0..4).map(|i| quota_slice(&format!("s{i}.slice"), Some(3.0))).collect();
        let rates = [Some(3.0); 4];
        assert!(plan_limit(&settings, 12.0, &slices, &rates).is_empty());
        for (name, cores) in plan_limit(&settings, 15.0, &slices, &rates) {
            slices.iter_mut().find(|s| s.name == name).unwrap().quota_cores = Some(cores);
        }
        let sum: f64 = slices.iter().filter_map(|s| s.quota_cores).sum();
        assert!(sum > 14.0 && sum <= 15.0 + 1e-9, "{sum}");
        assert!(plan_limit(&settings, 15.0, &slices, &rates).is_empty(), "and then it is quiet");
    }

    #[test]
    fn dropping_from_the_away_limit_takes_one_round_and_leaves_a_reservation_alone() {
        let settings = AgentSlices::default();
        let apply = |slices: &[Slice], plan: Vec<(String, f64)>| -> BTreeMap<String, f64> {
            let mut quotas: BTreeMap<String, f64> =
                slices.iter().map(|s| (s.name.clone(), s.quota_cores.unwrap())).collect();
            quotas.extend(plan);
            quotas
        };
        // Small steps that the damping alone would hold back.
        let slices = [
            quota_slice("a.slice", Some(5.5)),
            quota_slice("b.slice", Some(4.9)),
            quota_slice("c.slice", Some(4.6)),
        ];
        let rates = [Some(9.0), Some(9.0), Some(9.0)];
        let quotas = apply(&slices, plan_limit(&settings, 12.0, &slices, &rates));
        assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{quotas:?}");

        let slices = [
            quota_slice("a.slice", Some(6.0)),
            quota_slice("b.slice", Some(5.0)),
            quota_slice("t_res_7.slice", Some(4.0)),
        ];
        let plan = plan_reserved(&settings, 12.0, "t_res_7.slice", 4.0, &slices, &rates).unwrap();
        let quotas = apply(&slices, plan);
        assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{quotas:?}");
        assert_eq!(quotas["t_res_7.slice"], 4.0);
    }

    #[test]
    fn a_reserved_slice_already_at_its_cores_is_not_set_again() {
        let settings = AgentSlices::default();
        let slices = [quota_slice("a.slice", Some(8.0)), quota_slice("t_res_7.slice", Some(4.0))];
        let plan = plan_reserved(&settings, 12.0, "t_res_7.slice", 4.0, &slices, &[Some(9.0), Some(4.0)]).unwrap();
        assert!(plan.is_empty(), "{plan:?}");
    }

    #[test]
    fn a_reservation_that_would_starve_a_slice_is_refused() {
        let settings = AgentSlices::default();
        let slices: Vec<Slice> = (0..4).map(|i| quota_slice(&format!("s{i}.slice"), Some(3.0))).collect();
        let error = plan_reserved(&settings, 12.0, "t_res_7.slice", 9.0, &slices, &[None; 4]).unwrap_err();
        assert!(error.contains("at most 8 can be reserved"), "{error}");
        assert!(room_for(&settings, 12.0, 8.0, &slices).is_ok());
        assert!(room_for(&settings, 12.0, 8.5, &slices).is_err());
        assert!(room_for(&settings, 3.0, 2.0, &slices[..1]).is_ok());
    }

    #[test]
    fn builds_keep_their_own_minimum_beside_a_reservation() {
        let settings = AgentSlices { builds_slice: Some("builds.slice".into()), ..AgentSlices::default() };
        let slices = [
            quota_slice("a.slice", Some(5.0)),
            quota_slice("b.slice", Some(4.0)),
            quota_slice("builds-work.slice", Some(3.0)),
        ];
        // The agent slices ask for all they can get, the builds for nothing.
        let rates = [Some(9.0), Some(9.0), Some(0.0)];
        let run = "builds-t_res_7.slice";
        let plan: BTreeMap<String, f64> = plan_reserved(&settings, 12.0, run, 8.0, &slices, &rates).unwrap().into_iter().collect();
        assert_eq!(plan[run], 8.0);
        assert!(plan["builds-work.slice"] >= 1.99, "{plan:?}");
        assert!(plan.values().sum::<f64>() <= 12.0 + 1e-9, "{plan:?}");
        // The builds' share is kept free before the first build has started.
        let error = room_for(&settings, 12.0, 8.5, &slices[..2]).unwrap_err();
        assert!(error.contains("builds 2 (builds.min_cores)") && error.contains("at most 8 can"), "{error}");
        assert!(room_for(&settings, 12.0, 8.5, &slices).is_err());
    }

    #[test]
    fn a_slice_without_a_quota_means_the_reservation_is_not_in_force() {
        let slices = [quota_slice("a.slice", None), quota_slice("t_res_7.slice", Some(4.0))];
        assert!(!reservation_in_force(12.0, "t_res_7.slice", 4.0, &slices));
    }

    fn total(shares: &[f64]) -> f64 {
        shares.iter().sum()
    }

    #[test]
    fn allocation_never_exceeds_the_limit() {
        let cases: Vec<(f64, Vec<Option<f64>>, Vec<f64>)> = vec![
            (
                12.0,
                vec![Some(20.0), Some(20.0), Some(20.0)],
                vec![8.0, 12.0, 12.0],
            ),
            (12.0, vec![None, None], vec![12.0, 12.0]),
            (
                12.0,
                vec![Some(0.1), Some(0.1), Some(0.1)],
                vec![12.0, 12.0, 12.0],
            ),
            (2.0, vec![Some(5.0); 5], vec![2.0; 5]),
            (1.0, vec![None, Some(3.0), Some(0.0)], vec![1.0, 1.0, 1.0]),
        ];
        for (limit, demands, ceilings) in cases {
            let shares = allocate(limit, &vec![1.0; demands.len()], &demands, &ceilings);
            assert!(total(&shares) <= limit + 1e-9, "{shares:?} over {limit}");
            for (share, cap) in shares.iter().zip(&ceilings) {
                assert!(*share <= cap + 1e-9, "{share} over its ceiling {cap}");
            }
        }
    }

    #[test]
    fn every_slice_keeps_its_minimum() {
        let shares = allocate(12.0, &[1.0; 3], &[Some(30.0), Some(0.0), Some(30.0)], &[12.0; 3]);
        assert!(
            shares.iter().all(|share| *share >= 1.0 - 1e-9),
            "{shares:?}"
        );
        // With more slices than the limit allows a whole core each, they split it.
        let crowded = allocate(2.0, &[1.0; 4], &[Some(5.0); 4], &[2.0; 4]);
        assert!(
            crowded.iter().all(|share| (*share - 0.5).abs() < 1e-9),
            "{crowded:?}"
        );
    }

    #[test]
    fn idle_cores_go_to_busy_slices_and_ceilings_hold() {
        // A shared limit of 12 cores with one slice held to a ceiling of 8 inside it.
        let shares = allocate(
            12.0,
            &[1.0; 3],
            &[Some(20.0), Some(1.0), Some(1.0)],
            &[8.0, 12.0, 12.0],
        );
        assert!((shares[0] - 8.0).abs() < 1e-9, "{shares:?}");
        assert!((total(&shares) - 12.0).abs() < 1e-9, "{shares:?}");
        let busy_one = allocate(12.0, &[1.0; 2], &[Some(1.0), Some(30.0)], &[12.0, 12.0]);
        assert!(busy_one[1] >= 10.0 - 1e-9, "{busy_one:?}");
        assert!(allocate(12.0, &[], &[], &[]).is_empty());
    }

    #[test]
    fn a_new_slice_gets_a_fair_share_at_once() {
        let shares = allocate(12.0, &[1.0; 2], &[Some(30.0), None], &[12.0, 12.0]);
        assert!(
            (shares[0] - 6.0).abs() < 1e-9 && (shares[1] - 6.0).abs() < 1e-9,
            "{shares:?}"
        );
    }

    #[test]
    fn ceilings_take_the_lowest_matching_pattern() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        settings.slice_max_cores.insert("agent*".into(), 10.0);
        assert_eq!(ceiling(&settings, 12.0, "agents.slice"), 8.0);
        assert_eq!(ceiling(&settings, 12.0, "agentx.slice"), 10.0);
        assert_eq!(ceiling(&settings, 12.0, "other.slice"), 12.0);
        assert_eq!(ceiling(&settings, 6.0, "agents.slice"), 6.0);
    }

    #[test]
    fn quotas_move_only_by_a_big_enough_step() {
        assert_eq!(rounded(7.999), 7.99);
        assert_eq!(rounded(0.001), 0.01);
        assert!(!worth_changing(4.0, 4.9));
        assert!(!worth_changing(4.0, 3.1));
        assert!(worth_changing(4.0, 5.0));
        assert!(worth_changing(4.0, 3.0));
        // Above ten cores the step is a tenth of the quota.
        assert!(!worth_changing(15.0, 16.4));
        assert!(worth_changing(15.0, 16.5));
    }

    #[test]
    fn meter_reports_cores_since_the_last_round() {
        let slice = |usage| Slice {
            name: "a.slice".into(),
            weight: Some(20),
            quota_cores: None,
            usage_usec: Some(usage),
                populated: Some(true),
        };
        let mut meter = Meter::default();
        let start = Instant::now();
        assert_eq!(meter.sample(&[slice(0)], start), vec![None]);
        let rates = meter.sample(&[slice(4_000_000)], start + Duration::from_secs(2));
        assert!((rates[0].unwrap() - 2.0).abs() < 1e-9, "{rates:?}");
    }

    #[test]
    fn meter_smooths_a_single_busy_round() {
        let slice = |usage| Slice {
            name: "a.slice".into(),
            weight: Some(20),
            quota_cores: None,
            usage_usec: Some(usage),
                populated: Some(true),
        };
        let mut meter = Meter::default();
        let start = Instant::now();
        let second = Duration::from_secs(1);
        meter.sample(&[slice(0)], start);
        meter.sample(&[slice(1_000_000)], start + second);
        // One round at 7 cores after a round at 1 core moves the rate by a third.
        let rates = meter.sample(&[slice(8_000_000)], start + second * 2);
        assert!((rates[0].unwrap() - 3.0).abs() < 1e-9, "{rates:?}");
    }

    fn quota_slice(name: &str, quota: Option<f64>) -> Slice {
        Slice {
            name: name.into(),
            weight: Some(20),
            quota_cores: quota,
            usage_usec: Some(0),
                populated: Some(true),
        }
    }

    #[test]
    fn small_moves_are_left_alone_and_new_slices_are_set() {
        let settings = AgentSlices::default();
        // Targets near 5.5 and 6.5 against quotas of 6 each: under a core, so no call.
        let slices = [
            quota_slice("a.slice", Some(6.0)),
            quota_slice("b.slice", Some(6.0)),
        ];
        let plan = plan_limit(&settings, 12.0, &slices, &[Some(3.0), Some(30.0)]);
        assert!(plan.is_empty(), "{plan:?}");
        let fresh = [
            quota_slice("a.slice", Some(6.0)),
            quota_slice("c.slice", None),
        ];
        let plan = plan_limit(&settings, 12.0, &fresh, &[Some(3.0), None]);
        assert!(plan.iter().any(|(name, _)| name == "c.slice"), "{plan:?}");
    }

    #[test]
    fn a_big_increase_makes_room_with_small_decreases_first() {
        let settings = AgentSlices::default();
        // a wants all it can get; b and c each drop under a core, which alone
        // would be left alone, but a's increase needs the room.
        let slices = [
            quota_slice("a.slice", Some(4.0)),
            quota_slice("b.slice", Some(4.0)),
            quota_slice("c.slice", Some(4.0)),
        ];
        let rates = [Some(30.0), Some(1.6), Some(1.6)];
        let plan = plan_limit(&settings, 12.0, &slices, &rates);
        let mut quotas: BTreeMap<String, f64> =
            slices.iter().map(|s| (s.name.clone(), 4.0)).collect();
        for (name, cores) in &plan {
            quotas.insert(name.clone(), *cores);
            assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{plan:?}");
        }
        assert!(quotas["a.slice"] >= 5.0, "{plan:?}");
    }

    #[test]
    fn noisy_use_settles_without_a_call_every_round() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        let names = ["agents.slice", "ide_a.slice", "ide_d.slice"];
        let mut quotas = [None::<f64>; 3];
        let mut usage = [0u64; 3];
        let mut meter = Meter::default();
        let start = Instant::now();
        let mut seed: u64 = 7;
        let mut calls = 0;
        let rounds = 200;
        for round in 0..rounds {
            // Two busy slices whose wish moves between 3 and 11 cores at random.
            for (i, used) in usage.iter_mut().enumerate() {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let wish = if i == 0 {
                    0.3
                } else {
                    0.5 + (seed >> 33) as f64 / (1u64 << 31) as f64 * 8.0
                };
                let got = quotas[i].map_or(wish, |quota: f64| wish.min(quota));
                *used += (got * 3e6) as u64;
            }
            let slices: Vec<Slice> = (0..3)
                .map(|i| Slice {
                    name: names[i].into(),
                    weight: Some(20),
                    quota_cores: quotas[i],
                    usage_usec: Some(usage[i]),
                populated: Some(true),
                })
                .collect();
            let rates = meter.sample(&slices, start + Duration::from_secs(3 * round));
            for (name, cores) in plan_limit(&settings, 12.0, &slices, &rates) {
                let i = names.iter().position(|n| *n == name).unwrap();
                quotas[i] = Some(cores);
                calls += 1;
                let sum: f64 = quotas.iter().map(|q| q.unwrap_or(0.0)).sum();
                assert!(sum <= 12.0 + 1e-9, "round {round}: {quotas:?}");
            }
        }
        assert!(quotas[0].unwrap() <= 8.0);
        // Undamped, this made more than one call a round; now far fewer.
        assert!(calls < rounds / 4, "{calls} calls in {rounds} rounds");
    }

    #[test]
    fn plan_applies_decreases_before_increases_and_respects_ceilings() {
        let mut settings = AgentSlices::default();
        settings.slice_max_cores.insert("agents.slice".into(), 8.0);
        let slice = |name: &str, quota: Option<f64>| Slice {
            name: name.into(),
            weight: Some(20),
            quota_cores: quota,
            usage_usec: Some(0),
                populated: Some(true),
        };
        // Quotas set earlier add up to 20 cores, above the 12-core limit.
        let slices = [
            slice("agents.slice", Some(8.0)),
            slice("ide_a.slice", Some(4.0)),
            slice("ide_d.slice", Some(8.0)),
        ];
        let plan = plan_limit(
            &settings,
            12.0,
            &slices,
            &[Some(0.2), Some(10.0), Some(0.2)],
        );
        let before = |name: &str| {
            slices
                .iter()
                .find(|s| s.name == name)
                .unwrap()
                .quota_cores
                .unwrap()
        };
        let increases: Vec<bool> = plan
            .iter()
            .map(|(name, cores)| *cores > before(name))
            .collect();
        assert!(
            increases.windows(2).all(|pair| pair[0] <= pair[1]),
            "an increase came before a decrease: {plan:?}"
        );
        let mut quotas: BTreeMap<String, f64> = slices
            .iter()
            .map(|s| (s.name.clone(), before(&s.name)))
            .collect();
        quotas.extend(plan.iter().cloned());
        assert!(quotas.values().sum::<f64>() <= 12.0 + 1e-9, "{quotas:?}");
        assert!(quotas["agents.slice"] <= 8.0);
        assert!(
            quotas["ide_a.slice"] > 4.0,
            "the busy slice should grow: {quotas:?}"
        );
    }
}
