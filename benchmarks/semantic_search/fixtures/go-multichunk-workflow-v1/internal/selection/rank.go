package selection

import (
	"sort"
	"strconv"
	"strings"

	"synthetic/go-multichunk-workflow/internal/catalog"
	"synthetic/go-multichunk-workflow/internal/discovery"
)

// This file implements the deterministic presentation order for workflows that
// have already passed validation. Ranking never changes the allow/reject
// decision: a rejected workflow is rejected before it reaches this code, and a
// workflow that ranks last is still allowed. The separation matters because
// operators reasonably expect "not recommended" and "not permitted" to be
// distinct outcomes in the audit trail, and because a ranking change should
// never be able to widen what the system permits.

// Scored is one ranked workflow together with the arithmetic that produced its
// position.
//
// Reasons exists for explainability, not for scoring: the score is computed
// once in scoreWorkflow and the reason strings are appended as each component
// contributes. A caller may show them in a UI or copy them into an audit record,
// and a reviewer can recompute the score from the reasons without reading this
// file. The strings are stable enough to assert on in tests, but they are not a
// machine-readable contract; the numeric Score is.
//
// Two invariants hold for every value produced by Rank:
//
//   - Score is the sum of the numbers embedded in Reasons. A component that
//     contributes nothing still emits a "=0" or "=unknown" reason, so the two
//     can always be reconciled.
//   - The pair (Score, normalized ID) is unique within one ranking, because the
//     catalog rejects duplicate identifiers and the tiebreaker compares exactly
//     that pair before falling back to version. A caller may therefore use the
//     pair as a stable key when rendering a diff between two rankings.
type Scored struct {
	// Workflow is the catalog entry, already a defensive copy.
	Workflow catalog.Workflow
	// Score is the sum of the component contributions. Higher is better.
	Score int
	// Reasons lists the contributions in the order they were applied.
	Reasons []string
}

// Rank scores and orders workflows for a signal.
//
// The function is pure with respect to its inputs: it does not consult the
// discovery state, does not read the clock, and does not mutate the input slice.
// Two calls with equal inputs produce exactly equal output, including the order
// of equally scored workflows, because sortScored applies an explicit
// tiebreaker rather than relying on the stability of an unordered source.
//
// Workflows whose labels contradict the signal are still ranked; they simply
// score lower. Contradiction handling belongs to discovery.Filters, and
// duplicating it here would make the two paths disagree about which workflows
// were even eligible.
func Rank(workflows []catalog.Workflow, signal discovery.Signal) []Scored {
	ranked := make([]Scored, 0, len(workflows))
	for _, workflow := range workflows {
		score, reasons := scoreWorkflow(workflow, signal)
		ranked = append(ranked, Scored{
			Workflow: workflow,
			Score:    score,
			Reasons:  reasons,
		})
	}
	sortScored(ranked)
	return ranked
}

// scoreWorkflow computes the additive score for one workflow.
//
// Components, all deterministic:
//
//   - Label agreement: ten points per signal label that the workflow also
//     declares with an equal value. This dominates the score because an exact
//     selector match is the strongest evidence available without running the
//     workflow.
//   - Action readiness: up to thirty points for the summed weight of actions
//     whose own labels overlap the signal labels. The cap keeps a workflow with
//     many heavyweight actions from outranking an exact label match purely by
//     having a large action table.
//   - Severity fit: fifteen points when the workflow declares a severity at
//     least as high as the signal's, five when it declares a lower one, and no
//     points when either side is silent. A lower declared severity is not a
//     rejection; the workflow may still be the best available option, and the
//     selection validator has already decided that it is permitted.
//   - Ownership: five points when the workflow owner is non-empty. Operationally
//     owned workflows are preferred because there is someone to page.
//
// Severity comparison is local to this function rather than shared with the
// discovery package. Discovery compares a candidate against an operator-
// configured floor to decide eligibility; ranking compares a workflow against
// the signal to decide preference. The two comparisons use the same level
// names but different unknown-level semantics, so sharing an implementation
// would couple two policies that are allowed to diverge.
func scoreWorkflow(workflow catalog.Workflow, signal discovery.Signal) (int, []string) {
	score := 0
	reasons := make([]string, 0, 4)

	overlap := labelOverlap(workflow.Labels, signal.Labels)
	if overlap > 0 {
		contribution := overlap * 10
		score += contribution
		reasons = append(reasons, "label_agreement="+strconv.Itoa(contribution))
	} else {
		reasons = append(reasons, "label_agreement=0")
	}

	actionPoints := 0
	matchedActions := make([]string, 0, len(workflow.Actions))
	for _, action := range workflow.Actions {
		if labelOverlap(action.Labels, signal.Labels) == 0 {
			continue
		}
		matchedActions = append(matchedActions, action.Name)
		actionPoints += action.Weight
	}
	if actionPoints > 30 {
		actionPoints = 30
	}
	score += actionPoints
	if len(matchedActions) > 0 {
		sort.Strings(matchedActions)
		reasons = append(reasons, "action_readiness="+strconv.Itoa(actionPoints)+" via "+strings.Join(matchedActions, ","))
	} else {
		reasons = append(reasons, "action_readiness=0")
	}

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
	workflowSeverity := severityRank(workflow.Labels["severity"])
	signalSeverity := severityRank(signal.Severity)
	switch {
	case workflowSeverity == 0 || signalSeverity == 0:
		reasons = append(reasons, "severity_fit=unknown")
	case workflowSeverity >= signalSeverity:
		score += 15
		reasons = append(reasons, "severity_fit=15")
	default:
		score += 5
		reasons = append(reasons, "severity_fit=5")
	}

	if strings.TrimSpace(workflow.Owner) != "" {
		score += 5
		reasons = append(reasons, "owner_present=5")
	} else {
		reasons = append(reasons, "owner_present=0")
	}

	return score, reasons
}

// labelOverlap counts the signal labels that a workflow label set satisfies
// exactly.
//
// Keys are normalized through discovery.Normalize because a workflow authored
// with "team_owner" and a signal that carries "labels.team-owner" describe the
// same selector. Values are compared verbatim after trimming, so "Payments" and
// "payments" are different values; case folding a value would hide a real
// disagreement between the producer and the catalog author.
//
// An empty signal value contributes nothing. Empty values are exclusion
// requests, which discovery.Filters applies; counting them here would let a
// workflow gain score for a label the producer asked to exclude.
func labelOverlap(workflowLabels, signalLabels map[string]string) int {
	if len(workflowLabels) == 0 || len(signalLabels) == 0 {
		return 0
	}

	normalized := make(map[string]string, len(workflowLabels))
	for key, value := range workflowLabels {
		normalized[discovery.Normalize(key)] = value
	}

	matches := 0
	for key, want := range signalLabels {
		trimmed := strings.TrimSpace(want)
		if trimmed == "" {
			continue
		}
		if got, ok := normalized[discovery.Normalize(key)]; ok && strings.TrimSpace(got) == trimmed {
			matches++
		}
	}
	return matches
}

// sortScored orders the slice in place by descending score, then ascending
// workflow identifier, then ascending version.
//
// The identifier tiebreaker is compared in its normalized form so that the
// order does not change when a catalog author adjusts separators. Versioning
// rarely breaks a tie because the catalog keeps one version per identifier, but
// the comparison is present so that a future multi-version catalog does not
// acquire a nondeterministic order the day the invariant changes.
//
// The function sorts in place and returns nothing. Callers that need to keep the
// input order must pass a copy; Rank builds that copy, and the administrative
// tools that call sortScored directly are expected to own their slice.
func sortScored(items []Scored) {
	sort.SliceStable(items, func(i, j int) bool {
		if items[i].Score != items[j].Score {
			return items[i].Score > items[j].Score
		}
		left := catalog.Normalize(items[i].Workflow.ID)
		right := catalog.Normalize(items[j].Workflow.ID)
		if left != right {
			return left < right
		}
		return items[i].Workflow.Version < items[j].Workflow.Version
	})
}
