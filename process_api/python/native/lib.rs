//! `gammaboard_process._native`: the Rust SDK behind the Python process SDK.
//!
//! Python keeps the role classes, the runners and the NumPy arrays. This module
//! supplies what must agree with the host byte for byte: frame parsing, batch
//! validation, the evaluation row format and descriptor validation. Array
//! arguments are borrowed through the buffer protocol and never copied on the
//! way in; structured values cross as JSON text.

use std::io::{self, BufRead, Read};

use gammaboard_process as sdk;
use pyo3::buffer::{Element, PyBuffer};
use pyo3::exceptions::{PyEOFError, PyOSError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList};
use sdk::batch::{Layout, Weights};
use sdk::evaluation::{
    EvaluationBatch, EvaluationRequest, EvaluatorDescriptor, Observables, ResponseRows,
    SampleDetails, SampleDiagnostics,
};
use serde_json::Value;

fn invalid(error: impl ToString) -> PyErr {
    PyValueError::new_err(error.to_string())
}

fn sdk_error(error: sdk::Error) -> PyErr {
    PyValueError::new_err(String::from(error))
}

fn json<T: for<'de> serde::Deserialize<'de>>(what: &str, text: &str) -> PyResult<T> {
    serde_json::from_str(text).map_err(|error| invalid(format!("invalid {what}: {error}")))
}

/// The elements of a contiguous buffer, borrowed for as long as the buffer is held.
fn elements<T: Element>(buffer: &PyBuffer<T>) -> PyResult<&[T]> {
    if !buffer.is_c_contiguous() {
        return Err(PyTypeError::new_err("array must be C-contiguous"));
    }
    if buffer.item_count() == 0 {
        return Ok(&[]);
    }
    // The exporter keeps the memory alive and in place while `buffer` exists,
    // PyBuffer::get checked the element type and alignment, and the GIL is held.
    Ok(unsafe { std::slice::from_raw_parts(buffer.buf_ptr().cast::<T>(), buffer.item_count()) })
}

fn weights_mode(mode: &str) -> PyResult<Weights> {
    match mode {
        "unit" => Ok(Weights::Unit),
        "sampling" => Ok(Weights::Sampling),
        "observable" => Ok(Weights::Observable),
        other => Err(invalid(format!("unknown weights mode {other:?}"))),
    }
}

/// Batch validation for one domain.
#[pyclass(frozen, module = "gammaboard_process._native")]
struct BatchCodec {
    codec: sdk::BatchCodec,
}

#[pymethods]
impl BatchCodec {
    #[new]
    fn new(domain: &str) -> PyResult<Self> {
        Ok(Self {
            codec: sdk::BatchCodec::new(json("domain", domain)?).map_err(sdk_error)?,
        })
    }

    /// Check flat coordinate arrays, their row offsets and the weights against
    /// the domain. Offsets are given only for the widths the domain leaves open.
    #[pyo3(signature = (nr_samples, discrete, continuous, weights, discrete_offsets, continuous_offsets, mode))]
    #[allow(clippy::too_many_arguments)]
    fn validate(
        &self,
        nr_samples: usize,
        discrete: PyBuffer<i64>,
        continuous: PyBuffer<f64>,
        weights: Option<PyBuffer<f64>>,
        discrete_offsets: Option<Vec<usize>>,
        continuous_offsets: Option<Vec<usize>>,
        mode: &str,
    ) -> PyResult<()> {
        let weights = weights.as_ref().map(elements).transpose()?;
        self.codec
            .validate_parts(
                nr_samples,
                elements(&discrete)?,
                elements(&continuous)?,
                weights,
                Layout {
                    xs_discrete_offsets: discrete_offsets,
                    xs_continuous_offsets: continuous_offsets,
                },
                weights_mode(mode)?,
            )
            .map_err(sdk_error)
    }
}

/// Check an evaluator descriptor given as JSON.
#[pyfunction]
fn validate_descriptor(descriptor: &str) -> PyResult<()> {
    json::<EvaluatorDescriptor>("evaluator descriptor", descriptor)?
        .validate()
        .map_err(sdk_error)
}

/// Check an evaluation request against the descriptor it is addressed to.
#[pyfunction]
fn validate_request(request: &str, descriptor: &str) -> PyResult<()> {
    json::<EvaluationRequest>("evaluation request", request)?
        .validate(&json("evaluator descriptor", descriptor)?)
        .map_err(sdk_error)
}

/// Serializes evaluate responses; remembers whether the sparse definition was sent.
#[pyclass(module = "gammaboard_process._native")]
#[derive(Default)]
struct EvaluationEncoder {
    encoder: sdk::evaluation::EvaluationEncoder,
}

#[pymethods]
impl EvaluationEncoder {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    /// Encode `N × C` values and the requested per-sample channels. Returns the
    /// binary block and whether the response must carry the sparse definition.
    /// `snapshots`, `details` and `diagnostics` are JSON arrays of `N` objects;
    /// sparse contributions are `definition` (JSON) with `N` byte strings.
    #[pyo3(signature = (request, nr_samples, values, snapshots=None, definition=None, samples=None, details=None, diagnostics=None))]
    #[allow(clippy::too_many_arguments)]
    fn encode<'py>(
        &mut self,
        py: Python<'py>,
        request: &str,
        nr_samples: usize,
        values: PyBuffer<f64>,
        snapshots: Option<&str>,
        definition: Option<&str>,
        samples: Option<Vec<Bound<'py, PyBytes>>>,
        details: Option<&str>,
        diagnostics: Option<&str>,
    ) -> PyResult<(Bound<'py, PyBytes>, bool)> {
        let request: EvaluationRequest = json("evaluation request", request)?;
        let observables = match (snapshots, definition, samples) {
            (None, None, None) => None,
            (Some(snapshots), None, None) => Some(Observables::Snapshots(json(
                "observable snapshots",
                snapshots,
            )?)),
            (None, Some(definition), Some(samples)) => Some(Observables::Samples {
                definition: json("observable definition", definition)?,
                samples: samples
                    .iter()
                    .map(|sample| sample.as_bytes().to_vec())
                    .collect(),
            }),
            _ => return Err(invalid("mixed observable representations")),
        };
        let batch = EvaluationBatch {
            values: elements(&values)?.to_vec(),
            observables,
            details: details
                .map(|text| json::<Vec<SampleDetails>>("evaluation details", text))
                .transpose()?,
            diagnostics: diagnostics
                .map(|text| json::<Vec<SampleDiagnostics>>("evaluation diagnostics", text))
                .transpose()?,
        };
        let (response, binary) = self
            .encoder
            .encode(&batch, &request, nr_samples)
            .map_err(sdk_error)?;
        Ok((
            PyBytes::new(py, &binary),
            response.get("observable_schema").is_some(),
        ))
    }
}

const OPTIONAL_TIMES: [&str; 2] = [
    "total_canonical_sampling_preparation_time_ms",
    "total_canonical_physical_preparation_time_ms",
];

/// A flat JSON object of numbers and nulls as a dict.
fn record<'py>(py: Python<'py>, value: &impl serde::Serialize) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    let Value::Object(fields) = serde_json::to_value(value).map_err(invalid)? else {
        return Err(invalid("expected an object"));
    };
    for (name, field) in fields {
        match field.as_i64() {
            Some(count) => dict.set_item(name, count)?,
            None => dict.set_item(name, field.as_f64())?,
        }
    }
    Ok(dict)
}

/// Decode the binary block of an evaluate response into one tuple per sample:
/// `(values, observable, details, diagnostics)`, where `observable` is
/// `(tag, payload)` and absent channels are `None`.
#[pyfunction]
fn decode_rows<'py>(
    py: Python<'py>,
    request: &str,
    nr_samples: usize,
    binary: PyBuffer<u8>,
) -> PyResult<Bound<'py, PyList>> {
    let request: EvaluationRequest = json("evaluation request", request)?;
    let rows = PyList::empty(py);
    for row in ResponseRows::new(elements(&binary)?, nr_samples, &request) {
        let row = row.map_err(sdk_error)?;
        rows.append((
            row.values,
            row.observable
                .map(|(tag, payload)| (tag, PyBytes::new(py, payload))),
            row.details
                .map(|details| record(py, &details))
                .transpose()?,
            row.diagnostics
                .map(|diagnostics| {
                    let dict = record(py, &diagnostics)?;
                    // Serialization omits the optional timings that are absent.
                    let (_, _, optional) = diagnostics.fields();
                    for (name, time) in OPTIONAL_TIMES.iter().zip(optional) {
                        dict.set_item(name, time)?;
                    }
                    Ok::<_, PyErr>(dict)
                })
                .transpose()?,
        ))?;
    }
    Ok(rows)
}

/// Reads protocol frames from a Python binary stream with the SDK's framing
/// rules and size limits. The stream does the reading, so Python's signal
/// handling and any replacement of `sys.stdin` keep working, and the payloads
/// are the `bytes` objects it returned.
#[pyclass(frozen, module = "gammaboard_process._native")]
struct FrameReader {
    stream: Py<PyAny>,
}

/// The header lines of one frame, fetched one `readline` at a time so that
/// nothing past the header block is consumed.
struct HeaderLines<'a, 'py> {
    stream: &'a Bound<'py, PyAny>,
    line: Vec<u8>,
    position: usize,
}

impl Read for HeaderLines<'_, '_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let count = available.len().min(out.len());
        out[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl BufRead for HeaderLines<'_, '_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.position == self.line.len() {
            let line = self
                .stream
                .call_method1("readline", (sdk::wire::MAX_HEADER_LINE_BYTES + 1,))
                .map_err(io::Error::other)?;
            let line = line
                .downcast::<PyBytes>()
                .map_err(|_| io::Error::other(PyTypeError::new_err("stream must return bytes")))?;
            self.line.clear();
            self.line.extend_from_slice(line.as_bytes());
            self.position = 0;
        }
        Ok(&self.line[self.position..])
    }

    fn consume(&mut self, amount: usize) {
        self.position += amount;
    }
}

/// Exactly `length` bytes from the stream; its own `bytes` when one read suffices.
fn read_payload<'py>(stream: &Bound<'py, PyAny>, length: usize) -> PyResult<Bound<'py, PyBytes>> {
    let mut parts: Vec<Bound<'py, PyBytes>> = Vec::new();
    let mut remaining = length;
    while remaining > 0 {
        let chunk = stream.call_method1("read", (remaining,))?;
        let chunk = chunk
            .downcast_into::<PyBytes>()
            .map_err(|_| PyTypeError::new_err("stream must return bytes"))?;
        let size = chunk.as_bytes().len();
        if size == 0 || size > remaining {
            return Err(PyEOFError::new_err("worker stdin closed mid-frame"));
        }
        if size == length {
            return Ok(chunk);
        }
        remaining -= size;
        parts.push(chunk);
    }
    let joined: Vec<u8> = parts
        .iter()
        .flat_map(|part| part.as_bytes())
        .copied()
        .collect();
    Ok(PyBytes::new(stream.py(), &joined))
}

#[pymethods]
impl FrameReader {
    #[new]
    fn new(stream: Py<PyAny>) -> Self {
        Self { stream }
    }

    /// The next frame as `(json, binary)` bytes, or `None` at end of input.
    fn read_frame<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<Option<(Bound<'py, PyBytes>, Bound<'py, PyBytes>)>> {
        let stream = self.stream.bind(py);
        let mut lines = HeaderLines {
            stream,
            line: Vec::new(),
            position: 0,
        };
        match sdk::wire::read_header(&mut lines, &mut |_| Ok(())) {
            Ok(None) => Ok(None),
            Ok(Some((json, binary))) => Ok(Some((
                read_payload(stream, json)?,
                read_payload(stream, binary)?,
            ))),
            Err(error) => Err(match error.kind() {
                io::ErrorKind::UnexpectedEof => {
                    PyEOFError::new_err("worker stdin closed mid-frame")
                }
                io::ErrorKind::InvalidData => invalid(error),
                // An exception raised by the stream itself, such as KeyboardInterrupt.
                _ => match error.downcast::<PyErr>() {
                    Ok(raised) => raised,
                    Err(error) => PyOSError::new_err(error.to_string()),
                },
            }),
        }
    }
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("PROTOCOL", sdk::PROTOCOL)?;
    module.add("EVALUATION_PROTOCOL", sdk::evaluation::EVALUATION_PROTOCOL)?;
    module.add("JSON_RPC_VERSION", sdk::wire::JSON_RPC_VERSION)?;
    module.add("ERROR_CODE", sdk::wire::ERROR_CODE)?;
    module.add_class::<BatchCodec>()?;
    module.add_class::<EvaluationEncoder>()?;
    module.add_class::<FrameReader>()?;
    module.add_function(wrap_pyfunction!(validate_descriptor, module)?)?;
    module.add_function(wrap_pyfunction!(validate_request, module)?)?;
    module.add_function(wrap_pyfunction!(decode_rows, module)?)?;
    Ok(())
}
