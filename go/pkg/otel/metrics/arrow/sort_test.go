/*
 * Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 */

package arrow

import (
	"math"
	"testing"

	"github.com/stretchr/testify/assert"
	"go.opentelemetry.io/collector/pdata/pmetric"
)

// Scenario: exemplars, one per parent, mixing exemplars without a value with
// double exemplars, and double exemplars mixing NaN with repeated numbers.
// Guarantees: the default exemplar sort keeps every run that Encode
// delta encodes in ascending parent id order, so Encode never writes a parent
// id or delta larger than the largest parent id (a wrapped negative delta
// would be).
func TestExemplarSortKeepsParentIdsAscending(t *testing.T) {
	nan := math.NaN()
	f := func(v float64) *float64 { return &v }
	cases := map[string][]*float64{ // nil: exemplar without a value
		"without value": {f(1), nil, nil, nil, nil, f(1), nil, f(1), f(1), nil, f(1), f(1), nil},
		"NaN":           {f(nan), f(nan), f(2), f(nan), f(2), f(nan), f(nan), f(1), f(2), f(2), f(nan), f(2), f(1), f(nan)},
	}
	for name, values := range cases {
		t.Run(name, func(t *testing.T) {
			exemplars := make([]Exemplar, len(values))
			for i, v := range values {
				e := pmetric.NewExemplar()
				if v != nil {
					e.SetDoubleValue(*v)
				}
				exemplars[i] = Exemplar{ParentID: uint32(i), Orig: &e}
			}
			s := SortExemplarsByTypeValueParentId()
			s.Sort(exemplars)
			for _, e := range exemplars {
				assert.LessOrEqual(t, s.Encode(e.ParentID, e.Orig), uint32(len(values)-1))
			}
		})
	}
}

// Scenario: the number data point sorts that put the value before the parent
// id get points with one timestamp, mixing NaN with repeated numbers.
// Guarantees: every run that Encode delta encodes is in ascending parent id
// order, so Encode never writes a parent id or delta larger than the largest
// parent id.
func TestNumberDataPointSortWithNaNKeepsParentIdsAscending(t *testing.T) {
	nan := math.NaN()
	values := []float64{nan, nan, 2, nan, 2, nan, nan, 1, 2, 2, nan, 2, 1, nan}
	sorters := map[string]NumberDataPointSorter{
		"ByTypeValueTimestampParentID": SortNumberDataPointsByTypeValueTimestampParentID(),
		"ByTimestampTypeValueParentID": SortNumberDataPointsByTimestampTypeValueParentID(),
	}
	for name, s := range sorters {
		t.Run(name, func(t *testing.T) {
			dps := make([]DP, len(values))
			for i, v := range values {
				dp := pmetric.NewNumberDataPoint()
				dp.SetTimestamp(1)
				dp.SetDoubleValue(v)
				dps[i] = DP{ParentID: uint16(i), Orig: &dp}
			}
			s.Sort(dps)
			for _, dp := range dps {
				assert.LessOrEqual(t, s.Encode(dp.ParentID, dp.Orig), uint16(len(values)-1))
			}
		})
	}
}
