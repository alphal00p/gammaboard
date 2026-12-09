"""Keep representation normalization from hiding layout or moment differences."""
import copy
import unittest

from benchmarks.hepkit.run import equal, scientific


class HistogramNormalization(unittest.TestCase):
    def setUp(self):
        flow=dict(x_min=None,x_max=None,entry_count=0,sum_weights=0.,sum_weights_squared=0.)
        self.old=dict(bundle=dict(histograms=dict(h=dict(kind='continuous',x_min=0.,x_max=1.,
            sample_count=2,bins=[],underflow_bin=copy.deepcopy(flow),overflow_bin=copy.deepcopy(flow)))))
        self.new=copy.deepcopy(self.old)
        self.new['bundle']['histograms']['h']['underflow_bin']['x_max']=0.
        self.new['bundle']['histograms']['h']['overflow_bin']['x_min']=1.

    def test_implicit_flow_bounds_match_explicit_bounds(self):
        equal(scientific(self.old),scientific(self.new))
        self.assertIsNone(self.old['bundle']['histograms']['h']['underflow_bin']['x_max'])

    def test_wrong_explicit_boundary_is_rejected(self):
        self.new['bundle']['histograms']['h']['underflow_bin']['x_max']=.125
        with self.assertRaises(AssertionError):equal(scientific(self.old),scientific(self.new))

    def test_flow_moments_and_counts_are_still_checked(self):
        for field in ['entry_count','sum_weights','sum_weights_squared']:
            with self.subTest(field=field):
                changed=copy.deepcopy(self.new)
                changed['bundle']['histograms']['h']['underflow_bin'][field]=1
                with self.assertRaises(AssertionError):equal(scientific(self.old),scientific(changed))
