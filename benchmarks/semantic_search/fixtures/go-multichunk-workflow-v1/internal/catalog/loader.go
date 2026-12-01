package catalog

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"strings"
)

// This file continues the catalog package with document loading. It is kept
// separate from the model file so that the model can be imported by selection
// without pulling in encoding/json, and so that reviewers can reason about
// defaulting independently from validation.

// ErrEmptyCatalog is returned when the document decodes to zero entries. An
// empty catalog is treated as a configuration error rather than an empty result
// set, because discovery against an empty catalog can only ever fail closed at
// selection time; reporting the problem at load time names the real cause.
var ErrEmptyCatalog = errors.New("catalog: document contains no entries")

// LoadOptions controls decoding and defaulting of a catalog document.
//
// The struct is copied by value throughout the loader; callers may reuse one
// value for many Load calls without observing mutation.
type LoadOptions struct {
	// Strict rejects unknown JSON fields instead of ignoring them. Strict mode
	// is intended for fixture and CI use, where a typo in a field name should
	// fail loudly rather than silently fall back to a default.
	Strict bool
	// DefaultMaxAttempts is inherited by entries that omit max_attempts.
	DefaultMaxAttempts int
	// DefaultTimeoutSeconds is inherited by entries that omit timeout_seconds.
	DefaultTimeoutSeconds int
	// RequireOwner rejects entries without an owner.
	RequireOwner bool
	// MaxWorkflows caps the number of accepted entries. Zero means the package
	// default; a negative value disables the cap.
	MaxWorkflows int
}

// DefaultLoadOptions returns the options used when a caller has no opinion.
//
// Two attempts and a sixty second timeout are conservative: a workflow that
// needs more retries should say so in its own entry, and a workflow that needs
// a longer attempt should be visible in review. The cap of 512 entries is a
// guard against a misconfigured exporter dumping an unbounded table into
// memory, not a statement about how many workflows a deployment may own.
func DefaultLoadOptions() LoadOptions {
	return LoadOptions{
		Strict:                false,
		DefaultMaxAttempts:    2,
		DefaultTimeoutSeconds: 60,
		RequireOwner:          false,
		MaxWorkflows:          512,
	}
}

// withDefaults fills zero-valued numeric fields from DefaultLoadOptions.
//
// Booleans cannot distinguish "unset" from "explicitly false", so Strict and
// RequireOwner are never defaulted; only the numeric fields participate. This
// mirrors the configuration convention used elsewhere in the service: absence
// is expressed by omitting a field, not by writing its zero value. A negative
// MaxWorkflows is preserved because it is the documented way to disable the
// cap, and replacing it with the default would make the opt-out impossible.
func (o LoadOptions) withDefaults() LoadOptions {
	resolved := o
	defaults := DefaultLoadOptions()
	if resolved.DefaultMaxAttempts == 0 {
		resolved.DefaultMaxAttempts = defaults.DefaultMaxAttempts
	}
	if resolved.DefaultTimeoutSeconds == 0 {
		resolved.DefaultTimeoutSeconds = defaults.DefaultTimeoutSeconds
	}
	if resolved.MaxWorkflows == 0 {
		resolved.MaxWorkflows = defaults.MaxWorkflows
	}
	return resolved
}

// Load decodes a catalog document and returns the validated index.
//
// The function is all-or-nothing: the first malformed entry aborts the load and
// the caller receives no partial catalog. Errors wrap ErrInvalidWorkflow or
// ErrEmptyCatalog so that callers can classify them without string matching.
//
// Precedence is resolved in two stages. Load first resolves the loader's own
// zero values through withDefaults, then delegates each entry to
// rawEntry.workflow, where an explicitly authored value always beats the
// inherited option.
func Load(reader io.Reader, options LoadOptions) (*Catalog, error) {
	resolved := options.withDefaults()

	entries, err := decodeEntries(reader, resolved)
	if err != nil {
		return nil, err
	}
	if len(entries) == 0 {
		return nil, ErrEmptyCatalog
	}
	if resolved.MaxWorkflows > 0 && len(entries) > resolved.MaxWorkflows {
		return nil, fmt.Errorf(
			"%w: document contains %d entries, limit is %d",
			ErrInvalidWorkflow, len(entries), resolved.MaxWorkflows,
		)
	}

	workflows := make([]Workflow, 0, len(entries))
	for position, entry := range entries {
		workflow, err := entry.workflow(resolved)
		if err != nil {
			return nil, fmt.Errorf("entry %d (%q): %w", position, entry.ID, err)
		}
		workflows = append(workflows, workflow)
	}

	return NewCatalog(workflows)
}

// decodeEntries reads the document envelope and the raw entry list.
//
// The envelope is an object with a single "workflows" array. A bare array
// document is also accepted for hand-written fixtures, but the object form is
// preferred because it leaves room for document-level metadata without changing
// the decoding path.
func decodeEntries(reader io.Reader, options LoadOptions) ([]rawEntry, error) {
	if reader == nil {
		return nil, fmt.Errorf("%w: nil reader", ErrInvalidWorkflow)
	}

	payload, err := io.ReadAll(reader)
	if err != nil {
		return nil, fmt.Errorf("catalog: read document: %w", err)
	}
	trimmed := bytes.TrimSpace(payload)
	if len(trimmed) == 0 {
		return nil, ErrEmptyCatalog
	}

	var envelope struct {
		Workflows []rawEntry `json:"workflows"`
	}

	decoder := json.NewDecoder(bytes.NewReader(trimmed))
	if options.Strict {
		decoder.DisallowUnknownFields()
	}

	switch trimmed[0] {
	case '[':
		if err := decoder.Decode(&envelope.Workflows); err != nil {
			return nil, fmt.Errorf("catalog: decode entry array: %w", err)
		}
	case '{':
		if err := decoder.Decode(&envelope); err != nil {
			return nil, fmt.Errorf("catalog: decode document: %w", err)
		}
	default:
		return nil, fmt.Errorf("%w: document must begin with '[' or '{'", ErrInvalidWorkflow)
	}

	var trailing json.RawMessage
	for {
		if err := decoder.Decode(&trailing); err != nil {
			if errors.Is(err, io.EOF) {
				break
			}
			return nil, fmt.Errorf("catalog: trailing content: %w", err)
		}
		return nil, fmt.Errorf("%w: multiple JSON documents in one stream", ErrInvalidWorkflow)
	}

	return envelope.Workflows, nil
}

// rawEntry mirrors the on-disk entry shape. Pointer fields distinguish an
// omitted numeric from an explicit zero so that the precedence rules in
// rawEntry.workflow can be applied without guessing.
type rawEntry struct {
	ID             string            `json:"id"`
	Name           string            `json:"name"`
	Version        string            `json:"version"`
	Owner          string            `json:"owner"`
	Labels         map[string]string `json:"labels"`
	Actions        []Action          `json:"actions"`
	MaxAttempts    *int              `json:"max_attempts"`
	TimeoutSeconds *int              `json:"timeout_seconds"`
}

// workflow converts a decoded entry into the validated model shape, applying
// loader defaults only to fields the entry left absent.
//
// Entry-level values are never silently clamped: an explicit max_attempts of 99
// is passed through and rejected by validateWorkflow, which keeps the failure
// attributable to the author rather than to the loader. An explicit zero is
// likewise passed through, because a zero retry budget is a meaningful (if
// unusual) statement and must be rejected instead of quietly becoming two.
func (r rawEntry) workflow(options LoadOptions) (Workflow, error) {
	if strings.TrimSpace(r.ID) == "" {
		return Workflow{}, &ValidationError{Field: "id", Reason: "must not be empty"}
	}
	if options.RequireOwner && strings.TrimSpace(r.Owner) == "" {
		return Workflow{}, fmt.Errorf("%w: workflow %q", ErrInvalidWorkflow, r.ID)
	}

	attempts := options.DefaultMaxAttempts
	if r.MaxAttempts != nil {
		attempts = *r.MaxAttempts
	}
	timeout := options.DefaultTimeoutSeconds
	if r.TimeoutSeconds != nil {
		timeout = *r.TimeoutSeconds
	}

	actions := make([]Action, 0, len(r.Actions))
	for _, action := range r.Actions {
		action.Name = strings.TrimSpace(action.Name)
		actions = append(actions, action)
	}

	displayName := strings.TrimSpace(r.Name)
	if displayName == "" {
		// Fall back to the identifier so that an entry without a display name
		// still renders sensibly in operator output. Validation only requires
		// the result to be non-empty.
		displayName = strings.TrimSpace(r.ID)
	}

	version := strings.TrimSpace(r.Version)
	if version == "" {
		// The fallback is deliberately not configurable: a version is required
		// by validation, and inventing a different default per deployment would
		// make audit records incomparable across environments.
		version = "v1"
	}

	labels := mergeLabels(nil, r.Labels)
	for i, action := range actions {
		actions[i].Labels = mergeLabels(nil, action.Labels)
	}

	return Workflow{
		ID:             strings.TrimSpace(r.ID),
		DisplayName:    displayName,
		Version:        version,
		Owner:          strings.TrimSpace(r.Owner),
		Labels:         labels,
		Actions:        actions,
		MaxAttempts:    attempts,
		TimeoutSeconds: timeout,
	}, nil
}

// mergeLabels layers overrides on top of defaults and normalizes every key.
//
// Precedence is override-wins, and normalization is applied after the merge so
// that a default key written as "Team" and an override written as "team" are
// recognized as the same label. A nil override map returns a copy of the
// defaults rather than an alias, which keeps callers from mutating shared data
// through a merged result.
func mergeLabels(defaults, overrides map[string]string) map[string]string {
	if len(defaults) == 0 && len(overrides) == 0 {
		return map[string]string{}
	}
	merged := make(map[string]string, len(defaults)+len(overrides))
	for key, value := range defaults {
		merged[NormalizeLabel(key)] = value
	}
	for key, value := range overrides {
		merged[NormalizeLabel(key)] = value
	}
	return merged
}
