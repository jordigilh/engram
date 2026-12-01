// Package catalog owns the workflow catalog model used by the workflow
// discovery service.
//
// A catalog is an immutable-in-practice index of workflow definitions that the
// discovery and selection packages share. The index is keyed by a normalized
// workflow identifier so that callers may present identifiers with mixed case,
// internal whitespace, underscores, or leading separators without having to
// agree on a single spelling ahead of time.
//
// The package deliberately keeps policy out of the model: it validates shape
// (required fields, bounded retry counts, action weights, dependency closure)
// but never decides whether a workflow is allowed for a particular signal.
// That decision belongs to the selection package, which combines catalog
// membership with discovery-state membership.
package catalog

import (
	"errors"
	"fmt"
	"sort"
	"strings"
)

// ErrInvalidWorkflow is the sentinel wrapped by every validation failure so
// that a caller can distinguish "the catalog entry is malformed" from "the
// catalog could not be read at all". A lookup miss is reported by the boolean
// return of Catalog.Lookup instead of an error, because a miss is an expected
// outcome for an unknown identifier and not a malformed catalog.
var ErrInvalidWorkflow = errors.New("catalog: invalid workflow")

// Action is one executable step inside a workflow. Actions carry their own
// label set because discovery may return a workflow while only a subset of its
// actions is appropriate for the current signal.
type Action struct {
	// Name is unique within a workflow and is used as the ranking tiebreaker
	// when two actions contribute the same weight.
	Name string
	// Labels describe the action for label-based filtering. Keys are expected
	// to be normalized but validation tolerates unnormalized input by
	// normalizing on the fly.
	Labels map[string]string
	// Weight is the relative contribution of the action to a workflow score.
	Weight int
	// DependsOn lists sibling action names that must run first. The catalog
	// validates that every dependency exists inside the same workflow.
	DependsOn []string
}

// Workflow is a single catalog entry.
//
// The struct is a value type on purpose: callers receive copies from the
// catalog and cannot mutate the shared index by writing through a returned
// map. Clone exists for the cases where a caller needs to build a modified
// copy without touching the original.
type Workflow struct {
	// ID is the human-facing identifier. It is normalized for indexing but the
	// original spelling is preserved for display and audit records.
	ID string
	// DisplayName is shown to operators and may contain spaces.
	DisplayName string
	// Version is an opaque revision marker. It participates in equality of
	// clone comparisons but not in indexing, because the catalog keeps exactly
	// one active version per identifier.
	Version string
	// Owner is the team accountable for the workflow. The loader may require
	// it; the catalog model only records it.
	Owner string
	// Labels are the workflow-level selector labels.
	Labels map[string]string
	// Actions are the executable steps, in author-declared order.
	Actions []Action
	// MaxAttempts is the retry budget for the workflow as a whole.
	MaxAttempts int
	// TimeoutSeconds bounds a single attempt.
	TimeoutSeconds int
}

// Catalog is an indexed, read-mostly collection of workflows.
//
// The zero value is not usable; construct catalogs with NewCatalog. Reads are
// safe for concurrent use because the index is never mutated after
// construction, so no lock is required on the read path.
type Catalog struct {
	workflows map[string]Workflow
	order     []string
}

// NewCatalog validates every entry, rejects duplicate identifiers, and returns
// an index sorted by canonical key.
//
// Validation is intentionally eager: a catalog with one malformed entry is
// rejected as a whole, because a partially loaded catalog would make selection
// decisions depend on which entries happened to decode first. Duplicate
// detection uses the normalized identifier, so "Payments_Retry" and
// "payments-retry" collide and the second entry is rejected rather than
// silently shadowing the first.
func NewCatalog(workflows []Workflow) (*Catalog, error) {
	if len(workflows) == 0 {
		return nil, fmt.Errorf("%w: catalog contains no workflows", ErrInvalidWorkflow)
	}

	index := make(map[string]Workflow, len(workflows))
	order := make([]string, 0, len(workflows))
	for position, workflow := range workflows {
		if err := validateWorkflow(workflow); err != nil {
			return nil, fmt.Errorf("entry %d: %w", position, err)
		}
		key := Normalize(workflow.ID)
		if previous, exists := index[key]; exists {
			return nil, fmt.Errorf(
				"%w: duplicate identifier %q (already defined by %q)",
				ErrInvalidWorkflow, workflow.ID, previous.ID,
			)
		}
		index[key] = workflow.Clone()
		order = append(order, key)
	}

	sort.Strings(order)
	return &Catalog{workflows: index, order: order}, nil
}

// Lookup resolves an identifier to its catalog entry.
//
// The lookup normalizes the argument, so "Payments_Retry" and "payments-retry"
// resolve to the same workflow. The returned Workflow is a defensive copy:
// mutating its label map does not affect the catalog, which is what allows the
// selection package to annotate a candidate without coordinating with readers.
//
// A second return value of false means "not in the catalog". Callers must not
// treat that as an internal failure; it is the normal outcome for an identifier
// the operator invented.
func (c *Catalog) Lookup(id string) (Workflow, bool) {
	if c == nil {
		return Workflow{}, false
	}
	workflow, ok := c.workflows[Normalize(id)]
	if !ok {
		return Workflow{}, false
	}
	return workflow.Clone(), true
}

// SelectByLabel returns every workflow whose labels contain all pairs in the
// selector. An empty selector matches every workflow.
//
// Results are ordered by descending count of matched selector pairs and then by
// canonical key, which makes the output stable regardless of map iteration
// order. This ordering is a convenience for callers that need a deterministic
// list before scoring; it is not the ranking used for selection, and it does
// not consider signal severity. Use discovery/filters.ApplyLabelFilters when
// the caller needs exclusion rules as well as positive matches.
func (c *Catalog) SelectByLabel(selector map[string]string) []Workflow {
	if c == nil {
		return nil
	}

	type match struct {
		key   string
		score int
	}
	matches := make([]match, 0, len(c.order))
	for _, key := range c.order {
		workflow := c.workflows[key]
		matched := 0
		accepted := true
		for labelKey, want := range selector {
			got, ok := workflow.Labels[NormalizeLabel(labelKey)]
			if !ok {
				// Tolerate catalogs whose label keys were authored with the
				// original spelling rather than the normalized one. This is a
				// compatibility path, not the preferred representation.
				got, ok = workflow.Labels[labelKey]
			}
			if !ok || got != want {
				accepted = false
				break
			}
			matched++
		}
		if !accepted {
			continue
		}
		matches = append(matches, match{key: key, score: matched})
	}

	sort.SliceStable(matches, func(i, j int) bool {
		if matches[i].score != matches[j].score {
			return matches[i].score > matches[j].score
		}
		return matches[i].key < matches[j].key
	})

	selected := make([]Workflow, 0, len(matches))
	for _, item := range matches {
		selected = append(selected, c.workflows[item.key].Clone())
	}
	return selected
}

// NormalizeLabel converts a label selector key into its canonical form:
// trimmed, lowercased, with repeated "labels."/"label."/"metadata." prefixes
// stripped, underscores and whitespace folded into dashes, and dotted/slashed
// qualifiers such as "app.kubernetes.io/name" preserved. It is idempotent.
func NormalizeLabel(key string) string {
	normalized := strings.ToLower(strings.TrimSpace(key))
	for {
		stripped := false
		for _, prefix := range []string{"labels.", "label.", "metadata."} {
			if strings.HasPrefix(normalized, prefix) {
				normalized = strings.TrimPrefix(normalized, prefix)
				stripped = true
			}
		}
		if !stripped {
			break
		}
	}
	normalized = strings.TrimSpace(normalized)
	normalized = strings.ReplaceAll(normalized, "_", "-")
	normalized = strings.Join(strings.Fields(normalized), "-")
	return strings.Trim(normalized, "-")
}

// Normalize converts a workflow identifier into its canonical form: trimmed,
// lowercased, with underscores, slashes, dots, and whitespace folded into
// single dashes.
//
// Normalize is idempotent: Normalize(Normalize(id)) == Normalize(id). It does
// not reject characters; validation is responsible for reporting identifiers
// that normalize to an empty string. Callers that normalize label selector keys
// should use NormalizeLabel instead, which applies the label-key rules
// (prefix stripping, dotted/slashed qualifier preservation) rather than the
// identifier rules implemented here.
func Normalize(id string) string {
	lowered := strings.ToLower(strings.TrimSpace(id))
	if lowered == "" {
		return ""
	}

	var builder strings.Builder
	builder.Grow(len(lowered))
	lastDash := false
	for _, r := range lowered {
		switch {
		case r == '_' || r == ' ' || r == '\t' || r == '\n' || r == '/' || r == '\\' || r == '.':
			if !lastDash && builder.Len() > 0 {
				builder.WriteByte('-')
				lastDash = true
			}
		case r == '-':
			if !lastDash && builder.Len() > 0 {
				builder.WriteByte('-')
				lastDash = true
			}
		default:
			builder.WriteRune(r)
			lastDash = false
		}
	}

	return strings.Trim(builder.String(), "-")
}

// validateWorkflow checks the shape of a single entry. It returns a
// *ValidationError wrapped in ErrInvalidWorkflow so that the loader can map the
// failure onto a configuration error without parsing messages.
//
// Bounds are enforced on the authored value, never on a defaulted value: the
// loader applies defaults before calling NewCatalog, so a failure here always
// points at something the entry author wrote or omitted.
func validateWorkflow(workflow Workflow) error {
	if Normalize(workflow.ID) == "" {
		return fmt.Errorf("%w: identifier %q normalizes to an empty string", ErrInvalidWorkflow, workflow.ID)
	}
	if strings.TrimSpace(workflow.DisplayName) == "" {
		return &ValidationError{ID: workflow.ID, Field: "display_name", Reason: "must not be empty"}
	}
	if strings.TrimSpace(workflow.Version) == "" {
		return &ValidationError{ID: workflow.ID, Field: "version", Reason: "must not be empty"}
	}
	if workflow.MaxAttempts < 1 || workflow.MaxAttempts > 10 {
		return &ValidationError{
			ID:     workflow.ID,
			Field:  "max_attempts",
			Reason: fmt.Sprintf("must be between 1 and 10, got %d", workflow.MaxAttempts),
		}
	}
	if workflow.TimeoutSeconds < 5 || workflow.TimeoutSeconds > 3600 {
		return &ValidationError{
			ID:     workflow.ID,
			Field:  "timeout_seconds",
			Reason: fmt.Sprintf("must be between 5 and 3600, got %d", workflow.TimeoutSeconds),
		}
	}
	if len(workflow.Actions) == 0 {
		return &ValidationError{ID: workflow.ID, Field: "actions", Reason: "at least one action is required"}
	}

	seen := make(map[string]struct{}, len(workflow.Actions))
	for position, action := range workflow.Actions {
		name := strings.TrimSpace(action.Name)
		if name == "" {
			return &ValidationError{
				ID:     workflow.ID,
				Field:  fmt.Sprintf("actions[%d].name", position),
				Reason: "must not be empty",
			}
		}
		if _, duplicate := seen[name]; duplicate {
			return &ValidationError{
				ID:     workflow.ID,
				Field:  fmt.Sprintf("actions[%d].name", position),
				Reason: fmt.Sprintf("duplicate action %q", name),
			}
		}
		seen[name] = struct{}{}
		if action.Weight < 0 || action.Weight > 100 {
			return &ValidationError{
				ID:     workflow.ID,
				Field:  fmt.Sprintf("actions[%d].weight", position),
				Reason: fmt.Sprintf("must be between 0 and 100, got %d", action.Weight),
			}
		}
	}

	for position, action := range workflow.Actions {
		for _, dependency := range action.DependsOn {
			if dependency == action.Name {
				return &ValidationError{
					ID:     workflow.ID,
					Field:  fmt.Sprintf("actions[%d].depends_on", position),
					Reason: fmt.Sprintf("action %q depends on itself", action.Name),
				}
			}
			if _, ok := seen[dependency]; !ok {
				return &ValidationError{
					ID:     workflow.ID,
					Field:  fmt.Sprintf("actions[%d].depends_on", position),
					Reason: fmt.Sprintf("unknown dependency %q", dependency),
				}
			}
		}
	}

	return nil
}

// Clone returns a deep copy of the workflow. Maps and slices are duplicated so
// that a caller may annotate a copy without racing with readers of the shared
// catalog value. Label keys are normalized during the copy, which keeps the
// invariant that every catalog value exposes normalized keys even when the
// entry was authored with display casing.
func (w Workflow) Clone() Workflow {
	clone := w

	if w.Labels != nil {
		clone.Labels = make(map[string]string, len(w.Labels))
		for key, value := range w.Labels {
			clone.Labels[NormalizeLabel(key)] = value
		}
	}

	clone.Actions = make([]Action, len(w.Actions))
	for i, action := range w.Actions {
		clone.Actions[i] = action
		clone.Actions[i].DependsOn = append([]string(nil), action.DependsOn...)
		if action.Labels != nil {
			clone.Actions[i].Labels = make(map[string]string, len(action.Labels))
			for key, value := range action.Labels {
				clone.Actions[i].Labels[NormalizeLabel(key)] = value
			}
		}
	}

	return clone
}

// ValidationError describes a single malformed field inside a catalog entry.
// It is concrete rather than a bare string so that the loader can render the
// failing field in operator-facing diagnostics, and so that tests can assert on
// the field path without matching on human-readable prose.
type ValidationError struct {
	// ID is the workflow identifier as authored, not the normalized form.
	ID string
	// Field is a dotted path such as "actions[2].weight".
	Field string
	// Reason explains the violated constraint.
	Reason string
}

// Error implements the error interface.
func (e *ValidationError) Error() string {
	if e == nil {
		return "<nil>"
	}
	if e.ID == "" {
		return fmt.Sprintf("catalog: field %s: %s", e.Field, e.Reason)
	}
	return fmt.Sprintf("catalog: workflow %q field %s: %s", e.ID, e.Field, e.Reason)
}

// Unwrap reports the malformed-entry sentinel so errors.Is(err,
// ErrInvalidWorkflow) succeeds while callers can still inspect Field and Reason.
func (e *ValidationError) Unwrap() error {
	return ErrInvalidWorkflow
}
