;; Copyright The OpenTelemetry Authors
;; SPDX-License-Identifier: Apache-2.0

;; Implement the engine's component interfaces without a guest SDK or WASI sysroot.
(component
  (import "otel:otap-dataflow-plugin/otel-kernels@0.2.0"
    (instance $kernels (export "pdata" (type (sub resource)))))
  (alias export $kernels "pdata" (type $pdata))
  (core module $guest
    (memory (export "memory") 1)
    ;; Zero-initialized result at 16 represents Ok(()).
    (func (export "initialize") (result i32) i32.const 16)
    ;; Return a one-element output list at 48. The zeroed optional port
    ;; selects the default output. The pdata handle follows it at offset 12.
    (func (export "process") (param $input i32) (result i32)
      i32.const 32 i32.const 48 i32.store
      i32.const 36 i32.const 1 i32.store
      i32.const 60 local.get $input i32.store
      i32.const 32))
  (core instance $guest (instantiate $guest))
  (type $error (record (field "message" string)))
  (func $init async (result (result (error $error)))
    (canon lift (core func $guest "initialize") (memory (core memory $guest "memory"))))
  (type $output (record (field "port" (option string)) (field "data" (own $pdata))))
  (func $process async (param "data" (own $pdata)) (result (list $output))
    (canon lift (core func $guest "process") (memory (core memory $guest "memory"))))
  (instance $life (export "init-error" (type $error)) (export "initialize" (func $init)))
  (instance $processor (export "pdata" (type $pdata)) (export "output" (type $output))
    (export "process" (func $process)))
  (export "otel:otap-dataflow-plugin/lifecycle@0.2.0" (instance $life))
  (export "otel:otap-dataflow-plugin/processor@0.2.0" (instance $processor)))
