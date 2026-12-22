/*
 * Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 */

package arrow

import (
	"math"
	"testing"

	"github.com/stretchr/testify/assert"
	"go.opentelemetry.io/collector/pdata/pcommon"
)

// Scenario: Compare and IsLess are called with NaN on one or both sides.
// Guarantees: NaN has a fixed place (before every number, equal to NaN), so
// the attribute sorts that use these functions get a total order.
func TestCompareAndIsLessOrderNaN(t *testing.T) {
	one, nan := pcommon.NewValueDouble(1), pcommon.NewValueDouble(math.NaN())
	nan2 := pcommon.NewValueDouble(math.NaN())

	assert.Equal(t, 0, Compare(&nan, &nan2))
	assert.Equal(t, -1, Compare(&nan, &one))
	assert.Equal(t, 1, Compare(&one, &nan))

	assert.False(t, IsLess(&nan, &nan2))
	assert.True(t, IsLess(&nan, &one))
	assert.False(t, IsLess(&one, &nan))

	assert.False(t, Equal(&nan, &nan2), "NaN rows must stay out of delta runs")
}

// Scenario: the attribute sorts whose order puts the value before the parent
// id get one double attribute per parent, mixing NaN with repeated numbers.
// Guarantees: every run of equal key and value is in ascending parent id
// order, so Encode never writes a parent id or delta larger than the largest
// parent id (a wrapped negative delta would be).
func TestAttrsSortWithNaNKeepsParentIdsAscending(t *testing.T) {
	nan := math.NaN()
	doubles := []float64{nan, nan, 2, nan, 2, nan, nan, 1, 2, 2, nan, 2, 1, nan}
	maxID := uint32(len(doubles) - 1)

	t.Run("Attrs16ByTypeKeyValueParentId", func(t *testing.T) {
		attrs := make([]Attr16, len(doubles))
		for i, d := range doubles {
			v := pcommon.NewValueDouble(d)
			attrs[i] = Attr16{ParentID: uint16(i), Key: "k", Value: &v}
		}
		s := SortAttrs16ByTypeKeyValueParentId()
		s.Sort(attrs)
		for _, a := range attrs {
			assert.LessOrEqual(t, uint32(s.Encode(a.ParentID, a.Key, a.Value)), maxID)
		}
	})

	sorters32 := map[string]Attrs32Sorter{
		"Attrs32ByTypeKeyValueParentId": SortAttrs32ByTypeKeyValueParentId(),
		"Attrs32ByKeyValueParentId":     SortAttrs32ByKeyValueParentId(),
	}
	for name, s := range sorters32 {
		t.Run(name, func(t *testing.T) {
			attrs := make([]Attr32, len(doubles))
			for i, d := range doubles {
				v := pcommon.NewValueDouble(d)
				attrs[i] = Attr32{ParentID: uint32(i), Key: "k", Value: &v}
			}
			s.Sort(attrs)
			for _, a := range attrs {
				assert.LessOrEqual(t, s.Encode(a.ParentID, a.Key, a.Value), maxID)
			}
		})
	}
}
