import unittest
from collections import defaultdict

from benchmarks.synthetic.trace_report import (
    allocation_metrics,
    finishing_worker_timeline,
    record_batch_event,
)


def packet(worker, claim, start, end, submitted):
    def event(a, b):
        return {"pid": worker, "start": a, "end": b}

    return {
        "claimed": event(claim, claim),
        "evaluate_claim": event(start, end),
        "evaluate": event(start, end),
        "submitted": event(submitted, submitted),
    }


class TraceAllocationTests(unittest.TestCase):
    def test_repeated_reads_keep_first_availability_without_relaxing_consumption(self):
        batches = defaultdict(dict)
        repeated = defaultdict(int)
        event = {"name": "fetched", "id": 10, "task": 1, "samples": 32, "start": 2.0}
        record_batch_event(batches, event, repeated)
        record_batch_event(batches, {**event, "start": 1.0}, repeated)
        self.assertEqual(batches[10]["fetched"]["start"], 1.0)
        self.assertEqual(repeated["fetched"], 1)
        with self.assertRaisesRegex(ValueError, "sample count"):
            record_batch_event(batches, {**event, "samples": 64}, repeated)
        for name in [
            "inserted",
            "claimed",
            "evaluate",
            "submitted",
            "handoff",
            "merge",
        ]:
            record_batch_event(batches, {**event, "name": name}, repeated)
            with self.assertRaisesRegex(ValueError, "duplicate"):
                record_batch_event(batches, {**event, "name": name}, repeated)

    def test_finishing_worker_timeline_partitions_the_window_without_overlaps(self):
        rows = [
            packet("a", 0, 1, 3, 3.1),
            packet("a", 0.1, 4, 6, 6.1),
            packet("b", 0, 1.2, 3.2, 3.3),
            packet("b", 0.1, 4.2, 6.2, 6.3),
        ]
        x = finishing_worker_timeline(
            rows, {"start": 0, "end": 0.2}, {"start": 6.8, "end": 7}
        )
        self.assertAlmostEqual(sum(x.values()), 7)
        self.assertAlmostEqual(x["finishing_worker_evaluation_seconds"], 4)
        self.assertAlmostEqual(x["first_dispatch_seconds"], 1)
        self.assertAlmostEqual(x["finishing_worker_between_packets_seconds"], 1)

    def test_unstarted_claim_strands_work_after_other_worker_becomes_idle(self):
        rows = [
            packet("a", 0, 0, 10, 10.1),
            packet("a", 0.1, 10, 20, 20.1),
            packet("b", 0, 0, 2, 2.1),
        ]
        result = allocation_metrics(rows, {"a", "b"})
        self.assertAlmostEqual(result["tail_prefetch_hold_seconds"], 7.9)
        self.assertEqual(result["ideal_evaluation_seconds"], 11)
        self.assertEqual(result["max_worker_evaluation_seconds"], 20)

    def test_running_tail_cannot_be_reassigned_as_a_prefetched_packet(self):
        rows = [packet("a", 0, 0, 10, 10.1), packet("b", 0, 0, 2, 2.1)]
        self.assertEqual(
            allocation_metrics(rows, {"a", "b"})["tail_prefetch_hold_seconds"], 0
        )

    def test_unacknowledged_submission_is_not_counted_as_idle_capacity(self):
        rows = [
            packet("a", 0, 0, 10, 10.1),
            packet("a", 0.1, 10, 20, 20.1),
            packet("b", 0, 0, 2, 11),
        ]
        self.assertEqual(
            allocation_metrics(rows, {"a", "b"})["tail_prefetch_hold_seconds"], 0
        )


if __name__ == "__main__":
    unittest.main()
