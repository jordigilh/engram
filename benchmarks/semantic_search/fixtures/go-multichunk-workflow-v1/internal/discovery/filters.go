package discovery

import (
	"sort"
	"strings"
)

// Signal is the normalized form of an inbound alert or change event that should
// cause the service to look for a workflow.
//
// Signals arrive from many producers, so the struct keeps producer-specific
// detail in Labels and Annotations rather than growing a field per producer.
// Only ID, Namespace, and Severity carry semantics the discovery layer
// understands; everything else is selector material.
type Signal struct {
	// ID is the producer-side event identifier, used for audit correlation.
	ID string
	// Namespace scopes the signal to a tenant or cluster.
	Namespace string
	// Severity is a coarse producer-supplied level: info, warning, critical.
	Severity string
	// Labels are the positive selector hints the producer attached.
	Labels map[string]string
	// Annotations carry non-selector metadata such as runbook links.
	Annotations map[string]string
}

// Filters is the selector derived from a signal plus any operator overrides.
//
// MatchLabels must all be present for a candidate to pass. ExcludeLabels must
// all be absent; the value in the map is ignored because absence, not equality,
// is the condition. MinSeverity is compared with the candidate's declared
// severity using an ordered scale, and Limit caps the number of returned
// candidates after ordering (zero means unlimited).
type Filters struct {
	MatchLabels   map[string]string
	ExcludeLabels map[string]string
	MinSeverity   string
	Limit         int
}

// Candidate is one workflow offered by the upstream service, together with the
// selector-relevant attributes the service reported for it.
//
// Candidate is a discovery-layer type and intentionally not catalog.Workflow:
// the upstream service may offer a workflow that the local catalog has never
// heard of, and the selection layer is the place where that mismatch is turned
// into a rejection.
type Candidate struct {
	// WorkflowID is the upstream identifier, normalized by the caller.
	WorkflowID string
	// Labels are the workflow labels reported by the upstream service.
	Labels map[string]string
	// Severity is the highest severity the workflow declares support for.
	Severity string
	// Score is the upstream-provided ordering hint. Higher is more relevant.
	Score int
}

// FiltersFromSignal converts a signal into the selector used for discovery.
//
// The conversion is intentionally mechanical and lossless for non-empty labels:
// every non-empty signal label becomes a required match pair. A label whose
// value is empty is treated as an exclusion request instead, because producers
// use an empty value to mean "this workflow family must not be selected" and
// dropping the key entirely would silently widen the search.
//
// Severity is copied as-is. FiltersFromSignal never invents a minimum severity;
// if the signal has no severity, discovery is not narrowed by severity at all.
func FiltersFromSignal(signal Signal) Filters {
	filters := Filters{
		MatchLabels:   make(map[string]string, len(signal.Labels)),
		ExcludeLabels: make(map[string]string),
		MinSeverity:   strings.ToLower(strings.TrimSpace(signal.Severity)),
	}

	for key, value := range signal.Labels {
		normalizedKey := Normalize(key)
		if normalizedKey == "" {
			continue
		}
		trimmed := strings.TrimSpace(value)
		if trimmed == "" {
			filters.ExcludeLabels[normalizedKey] = ""
			continue
		}
		filters.MatchLabels[normalizedKey] = trimmed
	}

	if len(filters.ExcludeLabels) == 0 {
		filters.ExcludeLabels = nil
	}
	return filters
}

// Normalize converts a label key into its comparison form.
//
// Label keys and workflow identifiers follow different conventions, which is why
// this function is not catalog.Normalize. Label keys keep dots and slashes
// because they frequently carry structured prefixes such as
// "app.kubernetes.io/name", and folding those separators into dashes would make
// two distinct keys collide. What Normalize does do is lowercase the key, trim
// surrounding whitespace, strip the common "labels." / "label." / "metadata."
// prefixes, and fold underscores and spaces into dashes.
//
// Normalize is idempotent and returns an empty string only for input that has no
// usable characters after prefix stripping. Worked examples:
//
//	"team_owner"              -> "team-owner"
//	"labels.team-owner"       -> "team-owner"
//	"LABEL.Team Owner"        -> "team-owner"
//	"app.kubernetes.io/name"  -> "app.kubernetes.io/name"
//	"metadata."               -> ""
//
// The last example is the reason the function can return an empty string: a
// key that is nothing but a known prefix carries no information, and using it
// as a selector would match every candidate that happens to have an empty
// normalized form. FiltersFromSignal drops such keys instead of adding them.
//
// Compare with catalog.Normalize, which is the identifier rule: it folds dots
// and slashes into dashes and is used for workflow IDs. Applying the identifier
// rule to a label key would merge "app.kubernetes.io/name" and
// "app-kubernetes-io-name", which are different selectors in every catalog that
// uses the qualified form. The two functions share a name on purpose; the
// package qualifier is the disambiguation.
func Normalize(key string) string {
	normalized := strings.ToLower(strings.TrimSpace(key))
	for _, prefix := range []string{"labels.", "label.", "metadata."} {
		normalized = strings.TrimPrefix(normalized, prefix)
	}
	normalized = strings.TrimSpace(normalized)
	normalized = strings.ReplaceAll(normalized, "_", "-")
	normalized = strings.Join(strings.Fields(normalized), "-")
	return strings.Trim(normalized, "-")
}

// ApplyLabelFilters keeps the candidates that satisfy every condition in the
// filter and returns them ordered by descending upstream score, then by
// workflow identifier.
//
// The function copies the candidate slice before sorting so that callers can
// keep the upstream order for diagnostics. Severity comparison is skipped when
// either side is empty or unrecognized: a producer that does not declare
// severity should not be filtered out by an operator who did, and an unknown
// candidate severity is treated as the lowest level rather than as a match.
func ApplyLabelFilters(candidates []Candidate, filters Filters) []Candidate {
	retained := make([]Candidate, 0, len(candidates))
	severityRank := func(level string) int {
		switch strings.ToLower(strings.TrimSpace(level)) {
		case "critical":
			return 3
		case "warning":
			return 2
		case "info":
			return 1
		default:
			return 0
		}
	}
	floorRank := severityRank(filters.MinSeverity)

	for _, candidate := range candidates {
		if !filters.Matches(candidate.Labels) {
			continue
		}
		if floorRank > 0 {
			candidateRank := severityRank(candidate.Severity)
			if candidateRank == 0 || candidateRank < floorRank {
				continue
			}
		}
		retained = append(retained, candidate)
	}

	sort.SliceStable(retained, func(i, j int) bool {
		if retained[i].Score != retained[j].Score {
			return retained[i].Score > retained[j].Score
		}
		return retained[i].WorkflowID < retained[j].WorkflowID
	})

	if filters.Limit > 0 && len(retained) > filters.Limit {
		retained = retained[:filters.Limit]
	}
	return retained
}

// Matches reports whether a candidate label set satisfies the positive and
// negative conditions of the filter.
//
// Both the filter keys and the candidate keys are normalized at comparison time,
// which keeps the function correct for candidates that bypassed
// FiltersFromSignal. A positive pair that is present in the filter but absent
// from the candidate fails the whole match. An exclusion key that appears in the
// candidate with any value fails the match as well.
func (f Filters) Matches(labels map[string]string) bool {
	normalized := make(map[string]string, len(labels))
	for key, value := range labels {
		normalized[Normalize(key)] = value
	}

	for key, want := range f.MatchLabels {
		got, ok := normalized[Normalize(key)]
		if !ok || got != want {
			return false
		}
	}

	for key := range f.ExcludeLabels {
		if _, present := normalized[Normalize(key)]; present {
			return false
		}
	}

	return true
}

// MergeFilters layers an override filter on top of a base filter.
//
// Each scalar field follows override-wins when the override is non-zero, which
// lets an operator raise the severity floor or apply a limit without having to
// restate the whole selector. Map fields are merged key by key with the
// override winning on conflicts, and the result never aliases either input.
func MergeFilters(base, override Filters) Filters {
	merged := Filters{
		MatchLabels:   make(map[string]string, len(base.MatchLabels)+len(override.MatchLabels)),
		ExcludeLabels: make(map[string]string, len(base.ExcludeLabels)+len(override.ExcludeLabels)),
		MinSeverity:   base.MinSeverity,
		Limit:         base.Limit,
	}

	if len(base.MatchLabels) == 0 && len(override.MatchLabels) == 0 {
		merged.MatchLabels = nil
	}
	for key, value := range base.MatchLabels {
		merged.MatchLabels[Normalize(key)] = value
	}
	for key, value := range override.MatchLabels {
		merged.MatchLabels[Normalize(key)] = value
	}

	if len(base.ExcludeLabels) == 0 && len(override.ExcludeLabels) == 0 {
		merged.ExcludeLabels = nil
	}
	for key := range base.ExcludeLabels {
		merged.ExcludeLabels[Normalize(key)] = ""
	}
	for key := range override.ExcludeLabels {
		merged.ExcludeLabels[Normalize(key)] = ""
	}

	if override.MinSeverity != "" {
		merged.MinSeverity = override.MinSeverity
	}
	if override.Limit != 0 {
		merged.Limit = override.Limit
	}

	return merged
}

// The severity scale is defined once per call inside ApplyLabelFilters and is
// deliberately not exported: it is an eligibility rule, not a general ordering.
