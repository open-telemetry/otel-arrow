/*
 * Copyright The OpenTelemetry Authors
 * SPDX-License-Identifier: Apache-2.0
 */

package arrow_record

import (
	"encoding/json"
	"fmt"
	"math"
	"testing"

	"github.com/apache/arrow-go/v18/arrow/memory"
	"github.com/stretchr/testify/require"
	"go.opentelemetry.io/collector/pdata/pmetric"
	"go.opentelemetry.io/collector/pdata/pmetric/pmetricotlp"

	arrowpb "github.com/open-telemetry/otel-arrow/go/api/experimental/arrow/v1"
	"github.com/open-telemetry/otel-arrow/go/pkg/config"
	"github.com/open-telemetry/otel-arrow/go/pkg/otel/assert"
	acommon "github.com/open-telemetry/otel-arrow/go/pkg/otel/common/arrow"
)

// TestMetricsWithNoDictionary
// Initial dictionary index size is 0 ==> no dictionary.
func TestMetricsWithNoDictionary(t *testing.T) {
	t.Parallel()

	pool := memory.NewCheckedAllocator(memory.NewGoAllocator())
	defer pool.AssertSize(t, 0)

	producer := NewProducerWithOptions(
		config.WithAllocator(pool),
		config.WithNoDictionary(),
	)
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	consumer := NewConsumer()
	defer func() {
		if err := consumer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	stdTesting := assert.NewStdUnitTest(t)

	for i := 0; i < 300; i++ {
		metrics := GenerateMetrics(0, math.MaxUint8+1)
		batch, err := producer.BatchArrowRecordsFromMetrics(metrics)
		require.NoError(t, err)
		require.NotNil(t, batch)

		received, err := consumer.MetricsFrom(batch)
		require.NoError(t, err)
		require.Equal(t, 1, len(received))

		assert.Equiv(
			stdTesting,
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(metrics)},
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(received[0])},
		)
	}

	builder := producer.MetricsRecordBuilderExt()
	require.Equal(t, 0, len(builder.Events().DictionariesWithOverflow))
}

// TestMetricsMultiBatchWithDictionaryIndexChanges
// Initial dictionary size uint8.
// First batch of uint8 + 1 spans ==> dictionary overflow on 3 fields.
// Other consecutive batches should not trigger any other dictionary overflow.
func TestMetricsMultiBatchWithDictionaryIndexChanges(t *testing.T) {
	t.Parallel()

	pool := memory.NewCheckedAllocator(memory.NewGoAllocator())
	defer pool.AssertSize(t, 0)

	producer := NewProducerWithOptions(
		config.WithAllocator(pool),
		config.WithUint8InitDictIndex(),
		config.WithUint32LimitDictIndex(),
	)
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	consumer := NewConsumer()
	defer func() {
		if err := consumer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	stdTesting := assert.NewStdUnitTest(t)

	for i := 0; i < 10; i++ {
		metrics := GenerateMetrics(0, math.MaxUint8+1)
		batch, err := producer.BatchArrowRecordsFromMetrics(metrics)
		require.NoError(t, err)
		require.NotNil(t, batch)

		received, err := consumer.MetricsFrom(batch)
		require.NoError(t, err)
		require.Equal(t, 1, len(received))

		assert.Equiv(
			stdTesting,
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(metrics)},
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(received[0])},
		)
	}

	builder := producer.MetricsBuilder().RecordBuilderExt()
	dictionariesIndexTypeChanged := builder.Events().DictionariesIndexTypeChanged
	require.Equal(t, 2, len(dictionariesIndexTypeChanged))
	require.Equal(t, "uint16", dictionariesIndexTypeChanged["name"])
	require.Equal(t, "uint16", dictionariesIndexTypeChanged["description"])
}

// TestMetricsMultiBatchWithDictionaryOverflow
// Initial dictionary size uint8.
// First and second batch of uint8/2 spans (each) ==> no dictionary overflow.
// Third batch should trigger dictionary overflow.
// All other consecutive batches should not trigger any other dictionary overflow.
func TestMetricsMultiBatchWithDictionaryOverflow(t *testing.T) {
	t.Parallel()

	pool := memory.NewCheckedAllocator(memory.NewGoAllocator())
	defer pool.AssertSize(t, 0)

	producer := NewProducerWithOptions(
		config.WithAllocator(pool),
		config.WithUint8InitDictIndex(),
		config.WithUint32LimitDictIndex(),
	)
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	consumer := NewConsumer()
	defer func() {
		if err := consumer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	stdTesting := assert.NewStdUnitTest(t)

	for i := 0; i < 10; i++ {
		metrics := GenerateMetrics(i*((math.MaxUint8/2)+1), (math.MaxUint8/2)+1)
		batch, err := producer.BatchArrowRecordsFromMetrics(metrics)
		require.NoError(t, err)
		require.NotNil(t, batch)

		received, err := consumer.MetricsFrom(batch)
		require.NoError(t, err)
		require.Equal(t, 1, len(received))

		assert.Equiv(
			stdTesting,
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(metrics)},
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(received[0])},
		)
	}

	builder := producer.MetricsBuilder().RecordBuilderExt()
	dictionariesIndexTypeChanged := builder.Events().DictionariesIndexTypeChanged
	require.Equal(t, 2, len(dictionariesIndexTypeChanged))
	require.Equal(t, "uint16", dictionariesIndexTypeChanged["name"])
	require.Equal(t, "uint16", dictionariesIndexTypeChanged["description"])
}

// TestMetricsMultiBatchWithDictionaryLimit
// Initial dictionary size uint8.
// Limit dictionary index size is uint8.
// First batch of uint8 + 1 spans ==> dictionary index type limit reached so fallback to utf8 or binary.
func TestMetricsMultiBatchWithDictionaryLimit(t *testing.T) {
	t.Parallel()

	pool := memory.NewCheckedAllocator(memory.NewGoAllocator())
	defer pool.AssertSize(t, 0)

	producer := NewProducerWithOptions(
		config.WithAllocator(pool),
		config.WithUint8InitDictIndex(),
		config.WithUint8LimitDictIndex(),
	)
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	consumer := NewConsumer()
	defer func() {
		if err := consumer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	stdTesting := assert.NewStdUnitTest(t)

	for i := 0; i < 10; i++ {
		metrics := GenerateMetrics(0, math.MaxUint8+1)
		batch, err := producer.BatchArrowRecordsFromMetrics(metrics)
		require.NoError(t, err)
		require.NotNil(t, batch)

		received, err := consumer.MetricsFrom(batch)
		require.NoError(t, err)
		require.Equal(t, 1, len(received))

		assert.Equiv(
			stdTesting,
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(metrics)},
			[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(received[0])},
		)
	}

	builder := producer.MetricsBuilder().RecordBuilderExt()
	dictionaryWithOverflow := builder.Events().DictionariesWithOverflow
	require.Equal(t, 2, len(dictionaryWithOverflow))
	require.Equal(t, true, dictionaryWithOverflow["name"])
	require.Equal(t, true, dictionaryWithOverflow["description"])

	// name and description should be utf8 at this point and not dictionaries.
	require.Equal(t, "description:Str,id:U16,metric_type:U8,name:Str,resource:{id:U16,schema_url:Dic<U8,Str>},scope:{id:U16}", builder.SchemaID())
}

// Scenario: A single metrics batch contains more than 65535 (math.MaxUint16)
// distinct metric records, which overflows the uint16 record-ID counter used
// by the Arrow producer.
// Guarantees: BatchArrowRecordsFromMetrics returns ErrTooManyRecords instead of
// panicking, so an oversized batch surfaces as a recoverable error.
func TestMetricsBatchExceedingUint16ReturnsError(t *testing.T) {
	t.Parallel()

	pool := memory.NewCheckedAllocator(memory.NewGoAllocator())
	defer pool.AssertSize(t, 0)

	producer := NewProducerWithOptions(
		config.WithAllocator(pool),
		config.WithNoDictionary(),
	)
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	// math.MaxUint16 + 1 distinct metrics overflow the uint16 record-ID counter.
	metrics := GenerateMetrics(0, math.MaxUint16+1)
	batch, err := producer.BatchArrowRecordsFromMetrics(metrics)
	require.Error(t, err)
	require.ErrorIs(t, err, acommon.ErrTooManyRecords)
	require.Nil(t, batch)
}

// Scenario: A histogram data point has a non-empty bucket_counts list whose
// values are all zero, i.e. count == 0, which is valid OTLP.
// Guarantees: BatchArrowRecordsFromMetrics encodes the batch without
// panicking, the same way it does for histograms with non-zero buckets, and
// the zero bucket counts round-trip through the consumer unchanged.
func TestZeroCountHistogramDoesNotPanic(t *testing.T) {
	t.Parallel()

	stdTesting := assert.NewStdUnitTest(t)

	producer := NewProducer()
	defer func() {
		if err := producer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	metrics := GenerateZeroCountHistogramMetrics()

	var batch *arrowpb.BatchArrowRecords
	require.NotPanics(t, func() {
		var err error
		batch, err = producer.BatchArrowRecordsFromMetrics(metrics)
		require.NoError(t, err)
	})

	consumer := NewConsumer()
	defer func() {
		if err := consumer.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	received, err := consumer.MetricsFrom(batch)
	require.NoError(t, err)
	require.Equal(t, 1, len(received))

	assert.Equiv(
		stdTesting,
		[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(metrics)},
		[]json.Marshaler{pmetricotlp.NewExportRequestFromMetrics(received[0])},
	)
}

func GenerateZeroCountHistogramMetrics() pmetric.Metrics {
	metrics := pmetric.NewMetrics()

	m := metrics.ResourceMetrics().AppendEmpty().ScopeMetrics().AppendEmpty().Metrics().AppendEmpty()
	m.SetName("test.latency")

	dp := m.SetEmptyHistogram().DataPoints().AppendEmpty()
	dp.ExplicitBounds().FromRaw([]float64{1, 5, 10})
	dp.BucketCounts().FromRaw([]uint64{0, 0, 0, 0})
	dp.SetCount(0)

	return metrics
}

func GenerateMetrics(initValue int, metricCount int) pmetric.Metrics {
	metrics := pmetric.NewMetrics()

	rms := metrics.ResourceMetrics()
	rms.EnsureCapacity(1)

	rm := rms.AppendEmpty()
	rm.SetSchemaUrl("schema")

	sms := rm.ScopeMetrics()
	sms.EnsureCapacity(1)

	metricSet := sms.AppendEmpty().Metrics()
	metricSet.EnsureCapacity(metricCount)

	for i := 0; i < metricCount; i++ {
		metric := metricSet.AppendEmpty()
		metric.SetName(fmt.Sprintf("metric_%d", initValue+i))
		metric.SetDescription(fmt.Sprintf("metric_%d_description", initValue+i))
		gauge := metric.SetEmptyGauge()
		dp := gauge.DataPoints()
		dp.EnsureCapacity(1)
		dp.AppendEmpty().SetIntValue(int64(i))
	}

	return metrics
}
