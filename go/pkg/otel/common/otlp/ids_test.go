/*
 * Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 */

package otlp

import (
	"testing"

	"github.com/stretchr/testify/assert"
	"go.opentelemetry.io/collector/pdata/pcommon"
)

// Scenario: pairs of attribute sets that differ only in a value type, in an
// empty value, or in values that contain the characters the ids used as
// separators, at the top level and inside maps and slices.
// Guarantees: ResourceID and ScopeID give each member of a pair its own id,
// so the producer never merges two different resources or scopes.
func TestIDsSeparateDifferentAttributes(t *testing.T) {
	cases := []struct {
		name string
		a, b func(pcommon.Map)
	}{
		{"string vs int", func(m pcommon.Map) { m.PutStr("k", "1") }, func(m pcommon.Map) { m.PutInt("k", 1) }},
		{"bool vs string", func(m pcommon.Map) { m.PutBool("k", true) }, func(m pcommon.Map) { m.PutStr("k", "true") }},
		{"int vs double", func(m pcommon.Map) { m.PutInt("k", 1) }, func(m pcommon.Map) { m.PutDouble("k", 1) }},
		{"string vs bytes", func(m pcommon.Map) { m.PutStr("k", "6162") }, func(m pcommon.Map) { m.PutEmptyBytes("k").FromRaw([]byte("ab")) }},
		{"empty string vs empty value", func(m pcommon.Map) { m.PutStr("k", "") }, func(m pcommon.Map) { m.PutEmpty("k") }},
		{"empty value vs no attribute", func(m pcommon.Map) { m.PutEmpty("k") }, func(pcommon.Map) {}},
		{
			"value with separators vs two attributes",
			func(m pcommon.Map) { m.PutStr("a", "1,b:2") },
			func(m pcommon.Map) { m.PutStr("a", "1"); m.PutStr("b", "2") },
		},
		{
			"nested map value with separators vs two nested attributes",
			func(m pcommon.Map) { m.PutEmptyMap("m").PutStr("a", "1,b:2") },
			func(m pcommon.Map) { n := m.PutEmptyMap("m"); n.PutStr("a", "1"); n.PutStr("b", "2") },
		},
		{
			"slice element with separator vs two elements",
			func(m pcommon.Map) { m.PutEmptySlice("s").AppendEmpty().SetStr("a,b") },
			func(m pcommon.Map) {
				s := m.PutEmptySlice("s")
				s.AppendEmpty().SetStr("a")
				s.AppendEmpty().SetStr("b")
			},
		},
		{
			"map vs string that looks like a map",
			func(m pcommon.Map) { m.PutEmptyMap("m").PutStr("a", "1") },
			func(m pcommon.Map) { m.PutStr("m", "{a:1}") },
		},
	}
	for _, c := range cases {
		t.Run(c.name, func(t *testing.T) {
			ra, rb := pcommon.NewResource(), pcommon.NewResource()
			c.a(ra.Attributes())
			c.b(rb.Attributes())
			assert.NotEqual(t, ResourceID(ra, ""), ResourceID(rb, ""))

			sa, sb := pcommon.NewInstrumentationScope(), pcommon.NewInstrumentationScope()
			c.a(sa.Attributes())
			c.b(sb.Attributes())
			assert.NotEqual(t, ScopeID(sa, ""), ScopeID(sb, ""))
		})
	}
}

// Scenario: two scopes whose name and version differ, but whose name and
// version joined with the old "|version:" separator are the same text.
// Guarantees: ScopeID keeps the boundary between name and version.
func TestScopeIDSeparatesNameAndVersion(t *testing.T) {
	a, b := pcommon.NewInstrumentationScope(), pcommon.NewInstrumentationScope()
	a.SetName("a|version:b")
	b.SetName("a")
	b.SetVersion("b|version:")
	assert.NotEqual(t, ScopeID(a, ""), ScopeID(b, ""))
}

// Scenario: the same attributes inserted in a different order, including
// inside a nested map.
// Guarantees: ResourceID and ScopeID ignore attribute order, so equal
// resources and scopes are still grouped together.
func TestIDsIgnoreAttributeOrder(t *testing.T) {
	fill := func(m pcommon.Map, reverse bool) {
		puts := []func(){
			func() { m.PutStr("s", "x") },
			func() { m.PutInt("i", 1) },
			func() {
				n := m.PutEmptyMap("m")
				if reverse {
					n.PutStr("b", "2")
				}
				n.PutStr("a", "1")
				if !reverse {
					n.PutStr("b", "2")
				}
			},
		}
		if reverse {
			puts[0], puts[2] = puts[2], puts[0]
		}
		for _, put := range puts {
			put()
		}
	}
	ra, rb := pcommon.NewResource(), pcommon.NewResource()
	fill(ra.Attributes(), false)
	fill(rb.Attributes(), true)
	assert.Equal(t, ResourceID(ra, "url"), ResourceID(rb, "url"))

	sa, sb := pcommon.NewInstrumentationScope(), pcommon.NewInstrumentationScope()
	fill(sa.Attributes(), false)
	fill(sb.Attributes(), true)
	assert.Equal(t, ScopeID(sa, "url"), ScopeID(sb, "url"))
}
