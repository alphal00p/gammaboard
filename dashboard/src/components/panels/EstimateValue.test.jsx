import { fireEvent, render, screen } from '@testing-library/react';
import { expect, test, vi } from 'vitest';
import { EstimateValueBlock } from './BasicPanels';
import { formatF64Full, formatScientific } from '../../utils/formatters';
import {
  buildHistogramData,
  buildCdfBins,
  buildRelativeErrorStepData,
  normalizeGammaLoopHistogramBins
} from './histogramUtils';

vi.mock('../LatexFormula', () => ({ default: ({ latex }) => <span>{latex}</span> }));

test('expanded estimates pair the pooled error with its own mean', () => {
  render(
    <EstimateValueBlock
      value={{
        kind: 'estimate',
        value: 1.5,
        error: 0.5,
        estimator: 'stratified',
        pooled: { mean: 1.8, error: 0.7 }
      }}
    />
  );
  expect(screen.getByText('1.50(50)')).toBeInTheDocument();
  expect(screen.getByText('(33.3%)')).toBeInTheDocument();
  const summary = screen.getByRole('button', { name: 'Estimate details' });
  fireEvent.click(summary);
  expect(summary).toHaveAttribute('aria-expanded', 'true');
  expect(screen.getByText(/stratified_error =/)).toHaveTextContent(`mean = ${formatF64Full(1.5)}`);
  expect(screen.getByText(/stratified_error =/)).toHaveTextContent(`pooled_mean = ${formatF64Full(1.8)}`);
  expect(screen.getByText(/stratified_error =/)).toHaveTextContent(`pooled_error = ${formatF64Full(0.7)}`);
});

test('independent sums keep their primary error distinct from the pooled comparison', () => {
  render(<EstimateValueBlock value={{value:5,error:.25,estimator:'independent_sum',pooled:{mean:6,error:.5}}} />);
  fireEvent.click(screen.getByRole('button', {name:'Estimate details'}));
  expect(screen.getByText(/primary_error =/)).toHaveTextContent(`primary_error = ${formatF64Full(.25)}`);
  expect(screen.getByText(/pooled_error =/)).toHaveTextContent(`pooled_error = ${formatF64Full(.5)}`);
});

test('provisional means keep an unavailable error and pooled stages never imply stratified estimation', () => {
  const { rerender } = render(
    <EstimateValueBlock value={{ value: 1.5, error: null, estimator: 'pooled' }} />
  );
  expect(screen.getByText('· error unavailable')).toBeInTheDocument();
  fireEvent.click(screen.getByRole('button', { name: 'Estimate details' }));
  expect(screen.getByText(/stratified_error = not used/)).toHaveTextContent('pooled_error = unavailable');
  expect(screen.queryByText(/pooled_error = 0/)).not.toBeInTheDocument();
  rerender(
    <EstimateValueBlock
      value={{
        value: null,
        error: null,
        estimator: 'stratified',
        pooled: { mean: 1.5, error: null }
      }}
    />
  );
  expect(screen.getByText('Mean unavailable')).toBeInTheDocument();
  expect(screen.getByText(/stratified_error =/)).toHaveTextContent('insufficient stratum coverage');
  expect(formatF64Full(null)).toBe('n/a');
  expect(formatScientific(null)).toBe('n/a');
});

test('a one-attempt histogram preserves an unknown error through plotting and relative errors', () => {
  const bins = normalizeGammaLoopHistogramBins({
    sample_count: 1,
    bins: [{ x_min: 0, x_max: 1, sum_weights: 2, sum_weights_squared: 4 }]
  });
  expect(bins[0].value).toBe(2);
  expect(bins[0].error).toBeNull();
  const plotted = buildHistogramData(bins);
  expect(plotted[0].error).toBeNull();
  expect(buildRelativeErrorStepData(plotted)[0].relative_error).toBeNull();
});

test("uses stratified bin estimates instead of pooled sums and preserves unavailable coverage", () => {
  const h = {
    sample_count: 80,
    bins: [
      { x_min: 0, x_max: 1, sum_weights: 800, sum_weights_squared: 8000, estimate: { mean: 3, error: 0.25 }, pooled: { mean: 10, error: 0 } },
      { x_min: 1, x_max: 2, sum_weights: 0, sum_weights_squared: 0, estimate: { mean: null, error: null } }
    ]
  };
  const bins = normalizeGammaLoopHistogramBins(h);
  expect(bins[0].value).toBe(3);
  expect(bins[0].error).toBe(0.25);
  expect(bins[0].pooled.mean).toBe(10);
  expect(bins[1].value).toBeNaN();
  expect(bins[1].error).toBeNull();
});

test("cumulative views require cross-bin covariance and preserve unknown means", () => {
  const bins = buildCdfBins([
    { value: 2, error: 0.5, pooled: { mean: 3, error: 1 } },
    { value: -1, error: 0.5 },
    { value: null, error: null },
    { value: 1, error: 0.1 },
  ]);
  expect(bins[0].value).toBe(2);
  expect(bins[1].value).toBe(1);
  expect(bins[2].value).toBeNaN();
  expect(bins[3].value).toBeNaN();
  expect(bins.every((bin) => bin.error === null && bin.pooled === null)).toBe(true);
});

test("published means accept native coordinates and discrete IDs without losing errors", () => {
  const bins = buildHistogramData([
    { x_min: 0, x_max: 5, value: 0, error: 0 },
    { x_min: 5, x_max: 10, value: -2, error: null },
  ]);
  expect(bins).toMatchObject([
    { start: 0, stop: 5, x: 2.5, value: 0, error: 0 },
    { start: 5, stop: 10, x: 7.5, value: -2, error: null },
  ]);
  expect(buildHistogramData([{ start: null, stop: null, x_min: null, x_max: null,
    bin_id: 7, label: "graph", value: 3, error: 0.2 }])).toMatchObject([
    { start: 7, stop: 8, x: 7.5, value: 3, error: 0.2 },
  ]);
  expect(buildHistogramData([{ value: 3, error: 0.2 }])).toEqual([]);
});

test("centered observable errors survive cancellation and explicit unavailability", () => {
  const bins = normalizeGammaLoopHistogramBins({ sample_count: 2, bins: [
    { x_min: 0, x_max: 1, sum_weights: 200000001, sum_weights_squared: 20000000200000000, value: 100000000.5, error: 0.5 },
    { x_min: 1, x_max: 2, sum_weights: 0, sum_weights_squared: 0, value: null, error: null },
  ] });
  expect(bins[0].error).toBe(0.5);
  expect(bins[1].value).toBeNaN();
  expect(bins[1].error).toBeNull();
});
