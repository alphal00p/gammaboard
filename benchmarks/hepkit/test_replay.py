import json
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from gammaboard_process import Domain, GenerationStatus
from benchmarks.hepkit.replay import Replay


class ReplayTest(unittest.TestCase):
    def setUp(self):
        self.tmp=tempfile.TemporaryDirectory()
        self.path=Path(self.tmp.name)/"points.json"
        self.domain=Domain.from_dict({"discrete":{"axis_role":"integrand","branches":[
            {"index":0,"domain":{"rectangular":{"discrete_cardinalities":[2],"continuous_dims":1}}},
            {"index":1,"domain":{"rectangular":{"discrete_cardinalities":[3],"continuous_dims":2}}}]}})
        self.path.write_text(json.dumps({"samples":[
            {"discrete":[0,1],"continuous":[.25],"sampler_weight":4.},
            {"discrete":[1,2],"continuous":[.5,.75],"sampler_weight":6.}]}))

    def tearDown(self): self.tmp.cleanup()

    def make(self,**kw): return Replay(domain=self.domain,path=str(self.path),samples=7,window=3,**kw)

    def test_ragged_feedback_and_partial_tail(self):
        sampler=self.make()
        a=sampler.generate(2);b=sampler.generate(20)
        self.assertEqual(a.xs_discrete,[[0,1],[1,2]])
        self.assertEqual([len(x) for x in a.xs_continuous],[1,2])
        self.assertEqual([a.training_remaining,b.training_remaining],[3,1])
        self.assertIs(sampler.generate(20),GenerationStatus.WAITING)
        sampler.feedback(SimpleNamespace(values=[0.,0.]));sampler.feedback(SimpleNamespace(values=[0.]))
        c=sampler.generate(20);self.assertEqual(len(c.weights),3)
        sampler.feedback(SimpleNamespace(values=[0.,0.,0.]))
        d=sampler.generate(20);self.assertEqual(len(d.weights),1)
        sampler.feedback(SimpleNamespace(values=[0.]))
        self.assertIs(sampler.generate(20),GenerationStatus.FINISHED)
        self.assertEqual(sampler.returned,7)

    def test_restore_keeps_pending_draws(self):
        sampler=self.make();sampler.generate(2)
        restored=Replay.from_snapshot(snapshot=sampler.snapshot(),domain=self.domain,init_args=dict(path=str(self.path),samples=7,window=3))
        self.assertEqual(sampler.snapshot(),restored.snapshot())
        with self.assertRaises(ValueError):restored.feedback(SimpleNamespace(values=[0.]))

    def test_reject_invalid_leaf(self):
        data=json.loads(self.path.read_text());data["samples"][0]["discrete"]=[0,2];self.path.write_text(json.dumps(data))
        with self.assertRaises(ValueError):self.make()


if __name__=="__main__": unittest.main()
