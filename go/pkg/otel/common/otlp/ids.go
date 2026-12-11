/*
 * Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 */

package otlp

import (
	"math"
	"sort"
	"strconv"
	"strings"

	"go.opentelemetry.io/collector/pdata/pcommon"

	"github.com/open-telemetry/otel-arrow/go/pkg/otel/common"
)

// ResourceID and ScopeID return the keys used to group resources and scopes:
// two resources (or scopes) with the same key are encoded as one. Keys and
// string values are written with their length and every value with a type
// tag, so different inputs never share a key. Attribute order is ignored.
func ResourceID(r pcommon.Resource, schemaUrl string) string {
	var b strings.Builder
	AttributesId(r.Attributes(), &b)
	b.WriteString("|")
	b.WriteString(strconv.FormatUint(uint64(r.DroppedAttributesCount()), 10))
	b.WriteString("|")
	b.WriteString(schemaUrl)
	return b.String()
}

func AttributesId(attrs pcommon.Map, b *strings.Builder) {
	tmp := make(common.AttributeEntries, 0, attrs.Len())
	attrs.Range(func(k string, v pcommon.Value) bool {
		tmp = append(tmp, common.AttributeEntry{
			Key:   k,
			Value: v,
		})
		return true
	})
	sort.Stable(tmp)

	b.WriteString("{")
	for _, e := range tmp {
		writeString(b, e.Key)
		ValueID(e.Value, b)
	}
	b.WriteString("}")
}

// ValueID writes a value prefixed by a tag that identifies its type. Maps start
// with '{' and slices with '[', which no other tag uses.
func ValueID(v pcommon.Value, b *strings.Builder) {
	switch v.Type() {
	case pcommon.ValueTypeStr:
		b.WriteString("s")
		writeString(b, v.Str())
	case pcommon.ValueTypeInt:
		b.WriteString("i")
		b.WriteString(strconv.FormatInt(v.Int(), 10))
		b.WriteString(";")
	case pcommon.ValueTypeDouble:
		b.WriteString("d")
		writeUint(b, math.Float64bits(v.Double()))
	case pcommon.ValueTypeBool:
		if v.Bool() {
			b.WriteString("t")
		} else {
			b.WriteString("f")
		}
	case pcommon.ValueTypeMap:
		AttributesId(v.Map(), b)
	case pcommon.ValueTypeBytes:
		raw := v.Bytes().AsRaw()
		b.WriteString("y")
		writeUint(b, uint64(len(raw)))
		b.Write(raw)
	case pcommon.ValueTypeSlice:
		values := v.Slice()
		b.WriteString("[")
		for i := 0; i < values.Len(); i++ {
			ValueID(values.At(i), b)
		}
		b.WriteString("]")
	case pcommon.ValueTypeEmpty:
		b.WriteString("e")
	default:
		panic("unsupported value type")
	}
}

func ScopeID(is pcommon.InstrumentationScope, schemaUrl string) string {
	var b strings.Builder
	b.WriteString("name:")
	writeString(&b, is.Name())
	b.WriteString("|version:")
	writeString(&b, is.Version())
	b.WriteString("|")
	AttributesId(is.Attributes(), &b)
	b.WriteString("|")
	b.WriteString(strconv.FormatUint(uint64(is.DroppedAttributesCount()), 10))
	b.WriteString("|")
	b.WriteString(schemaUrl)
	return b.String()
}

// writeUint writes n followed by ';'.
func writeUint(b *strings.Builder, n uint64) {
	b.WriteString(strconv.FormatUint(n, 10))
	b.WriteString(";")
}

// writeString writes the length of s, then s.
func writeString(b *strings.Builder, s string) {
	writeUint(b, uint64(len(s)))
	b.WriteString(s)
}
