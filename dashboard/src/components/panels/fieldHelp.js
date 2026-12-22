const campaignHelp = {
  min_evaluators_per_run: "Minimum evaluator allocation for each scheduled child. Effective concurrency is limited by the assigned evaluator count divided by this minimum, and by sampler availability.",
  allocation_window_samples: "Maximum additional sample budget granted to a child in one scheduling window. This is a sample count, not a batch size or a time interval. Scheduling changes request draining of existing work against the revised grant; already generated samples can overshoot it.",
  min_samples_per_child: "Pilot samples required from each child's final publishing stage before variance-based allocation. Earlier non-publishing training samples do not satisfy this pilot minimum, but do count toward the campaign's total sample cap.",
  min_total_samples: "Minimum total samples across the campaign's children before an error target can stop the campaign. This includes earlier stages such as training.",
  max_total_samples: "Counts samples from all stages of current children, including training and work done before adoption. Unused grants reserve capacity. Releasing or deleting a child frees its share of the budget.",
  max_active_runs: "Upper limit on concurrently scheduled children. Each child also needs a sampler and the configured minimum evaluator allocation, so available workers can reduce actual concurrency.",
  requested_concurrency: "Upper limit on concurrently scheduled children. Available sampler and evaluator workers can reduce actual concurrency.",
  worker_capacity: "Number of children the assigned workers can support, capped by the configured concurrency. Each child requires one sampler and at least the configured minimum number of evaluators.",
  selected_children: "Children currently selected by the campaign scheduler. Other children may retain active tasks while waiting for another scheduling window.",
  absolute_error: "Stop target for the absolute standard error of the combined campaign estimate, after minimum sample requirements are satisfied.",
  relative_error: "Stop target for standard error divided by the magnitude of the combined campaign estimate, after minimum sample requirements are satisfied. The configured value is a fraction, not a percentage.",
};

const recentHelp = "Recent-weighted: every report adds its counters to running sums that decay by e^(−Δt / 60 s), and this value divides two of those sums. The last minute carries about 63% of the weight and the last three minutes about 95%. It ignores the selected interval and changes only when the worker reports; check the worker's report age.";
const lifetimeHelp = "Lifetime: the ratio of this worker's summed counters over every report for this task, independent of the selected interval.";
// What each per-worker evaluator column divides.
function evaluatorColumn(label) {
  if (/^compute/i.test(label)) return "Compute seconds / busy-meter seconds.";
  if (/^i\/o/i.test(label)) return "Queue and database seconds, including waits / busy-meter seconds. Can overlap compute.";
  if (/samples \/ s$/i.test(label)) return "Evaluated samples / reporting seconds.";
  if (/µs\/sample/.test(label)) return "Operation seconds / evaluated samples, in µs, including time spent in intervals without samples. Operations can overlap.";
  if (label === "Evaluated samples") return "Samples this worker evaluated for this task.";
  return null;
}

// Scope definitions to their owning panel: an allocation window is not a
// stratum's observed allocation, and campaign variance shares refer to children.
export function fieldHelp(key = "", label = "", panelId = "") {
  if (["task_summary", "campaign_combined_result"].includes(panelId) && campaignHelp[key]) return campaignHelp[key];
  if (["evaluator_diagnostics", "evaluator_lifetime"].includes(panelId) && evaluatorColumn(label)) {
    return label === "Evaluated samples" ? evaluatorColumn(label) : `${evaluatorColumn(label)} ${panelId === "evaluator_lifetime" ? lifetimeHelp : recentHelp}`;
  }
  if (panelId === "database_payload_traffic" && /rate|\/s|\/sample/i.test(label)) return `"All" rows cover the selected interval. Worker rows are recent-weighted (τ = 60 s): bytes, operations and samples decay by e^(−Δt / 60 s), so they ignore the selected interval. "Selected workers" adds the chosen workers' own rates. Totals are always lifetime totals.`;
  if (panelId === "campaign_combined_result" && key === "coverage") return "Children with usable published results contribute even if they later fail. A partial result excludes children without usable data; missing contributions are not measured zeros.";
  if (panelId === "campaign_children") {
    if (label.endsWith(" pull (σ)")) return "(Child estimate − child target) / √(sampling error² + target error²), assuming independent uncertainties. Uses the signed estimate before the campaign coefficient. Positive values lie above the target. Missing targets or sampling errors, and zero combined uncertainty, are unavailable. Absolute-component means have no corresponding signed-integral pull.";
    if (label === "core-hours") return "Allocated core-hours across this child's sample tasks with publish_result = true, including active tasks and recorded worker allocation time. This is allocated time, not measured CPU utilization. Non-publishing training and setup tasks are excluded.";
    if (label === "coeff") return "Coefficient multiplying this child's contribution to the campaign estimate. Its squared coefficient multiplies the child's variance.";
    if (label === "var ctrb (%)") return "This child's coefficient-squared-weighted variance divided by the total reported campaign variance, summed over the displayed result components. Requires available child uncertainties and a nonzero total variance.";
    if (label === "samples") return "Samples in the child's published result. Earlier non-publishing training stages are excluded here, but count toward the campaign's total sample budget.";
  }
  const stratum = ["stratum_results", "strata"].includes(panelId);
  if (key === "training_projection") return "Projection used to train the sampler and calculate training ESS. GammaLoop accepts real, imag, abs (complex magnitude), abs_sq (squared magnitude), or a named combination of bins from one or more observables on the same draw. With group_mean the projection acts on the average of the views. Vector estimators use a named component or the Euclidean norm.";
  if (key.endsWith("_mean_abs")) return "Mean of absolute weighted component values, including zero contributions. Stratified estimates sum conditional absolute means and their independent variances. This is not the absolute value of the signed mean.";
  const name = `${key} ${label}`.toLowerCase();
  if (key === "campaign_statistics") return "Campaign means combine independently normalized child estimates with signed coefficients. RSD = sqrt(total contributing samples) × combined standard error / |combined estimate|. Training ESS is the sample-count-weighted child ESS, respecting each child's strata; coefficients do not change sampler efficiency. These are campaign diagnostics, not pooled-sample statistics. Bands show approximate one-standard-error uncertainties where the required moments are recorded. Partial coverage changes as children publish. Historical points absent from storage are not reconstructed.";
  if (/\brsd\b|_rsd\b/.test(name)) return "RSD = sqrt(N) × SE(estimate) / |estimate|. It uses the signed component and the primary estimator's standard error, including stratified uncertainty where applicable. It stays roughly constant during inference with a fixed proposal. A zero estimate gives infinity for nonzero error; 0/0 is undefined. Plot bands show approximate one-standard-error uncertainty when third and fourth moments for the estimator are recorded, including mean/variance covariance.";
  if (/\bess\b|_ess\b/.test(name)) return "Normalized training ESS = (Σ|w|)² / (N Σw²), where w is the weighted training projection and zero-valued misses count as samples. Values range from 0 to 1. " + (panelId === "stratum_results" ? "This value uses the requested stratum's samples." : "For partitioned sampling the aggregate is Σ(Nₛ × ESSₛ) / ΣNₛ, using each requested stratum separately.") + " Plot bands use fourth moments and the absolute third moment, including their covariance. They are omitted when the required conditional or historical moments are missing.";
  if (key === "estimator") return "Pooled estimates use all weighted draws together, including zeros from stratum misses. Stratified estimates sum stratum contributions with errors combined in quadrature. An independent sum combines separate runs with their campaign coefficients. Every reported error belongs to its own estimator's mean.";
  if (key === "uncertainty_status" || label === "Uncertainty") return "Unavailable uncertainty is not zero. Stratified errors require sufficient attempts and matches in every stratum. No observed matches do not establish that a stratum has zero integral.";
  if ((stratum && /probability/.test(name)) || label === "Exact requested p") return "The proposal's probability of requesting this stratum. This differs from its observed allocation and from the chance that a proposed point actually lands in its intended stratum.";
  if (stratum && /allocation/.test(name)) return "Attempted draws assigned to this stratum divided by all attempted draws. This is the observed allocation, not the exact proposal probability.";
  if (stratum && /match fraction|hit rate/.test(name)) return "Matches divided by attempts in the requested stratum. A mismatch contributes zero to the masked estimate and training statistics.";
  if (stratum && /attempts|matches/.test(name)) return /matches/.test(name) ? "Draws whose actual stratum matches their requested stratum." : "All draws requested from this stratum, including mismatches and zero contributions.";
  if (stratum && /variance share|share of.*variance/.test(name)) return "This stratum's reported variance divided by the total reported variance. It requires available stratum errors and a nonzero total variance.";
  if (/impact/.test(name)) return "Magnitude of the largest weighted contribution relative to the magnitude of the estimated sum. For a stratum, the comparison uses that stratum's conditional contribution.";
  if (/max.*weight|weighted value/.test(name)) return "The integrand contribution after applying the returned Jacobian and sampling weights. The corresponding sample point retains the full coordinates and weight factors.";
  if (/compute.*busy|i\/o.*active|compute activity|i\/o activity/.test(name)) return "Time-weighted activity across reporting workers: 100 × total active time / total observed time. Compute and I/O can overlap; these are not CPU/GPU utilization percentages. Queue/database work and waits are I/O; waiting for new work is idle.";
  if (["activity", "performance_overview", "task_totals", "measurement_window", "worker_coverage", "campaign_activity", "campaign_totals"].includes(panelId) && /coverage|report age|measurement window/.test(name)) return "Coverage and report age describe the workers and observations available in the selected measurement window. Missing or stale reports are unavailable, not zero activity.";
  if (/accepted.*\/s|samples\/s|throughput/.test(name)) return "Accepted sample progress per second over the selected measurement window. Retries and unaccepted evaluations are not additional progress.";
  if (/fetch wait|submit wait|queue wait/.test(name)) return "Elapsed waiting time for this operation. Operations can overlap, so individual waits must not be added to infer total utilization.";
  if (/target divisor|pdf divisor/.test(name)) return "Divisor applied to the raw slice values for the selected normalization. The resulting curve describes the displayed slice, not a full-domain integral.";
  if (/slice integral|grid pdf integral/.test(name)) return "Integral over the displayed slice or query grid. It is distinct from a full-domain normalization; grid estimates can miss narrow or unsampled regions.";
  if (/leakage|outside intended cell|mixture mass|target share on slice/.test(name)) return "Mass estimated on the displayed slice using actual stratum membership. Leakage measures proposal mass outside its intended cell. These grid estimates are not full-domain probabilities.";
  if ((key === "count" || label === "Samples") && panelId === "estimate_summary") return "Number of attempted draws in this accumulator, including zero-valued misses. This is the N used in RSD and normalized ESS.";
  if (/effective.source/.test(name)) return "The task or persisted stage from which this effective configuration was resolved. It can differ from the run's original definition.";
  return null;
}
