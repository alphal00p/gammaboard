"""Small guards for the scientific reproduction driver; full execution is separate."""
import unittest
import json
import tomllib
from pathlib import Path
from string import Template
from reproduce import assess, points_for, references, COMPONENTS


class ReproductionTests(unittest.TestCase):
    def test_rendered_run_template_is_valid_toml(self):
        source = Path(__file__).with_name('run.toml.in').read_text()
        card = Template(source).substitute(
            name=json.dumps('example'), reference='{ eps_m2 = 1.0, eps_m1 = 2.0, eps_0 = 3.0 }',
            worker=json.dumps('/path with spaces/evaluator'), cwd=json.dumps('/tmp'),
            artifact=json.dumps('/tmp/integrand.json'), mode=json.dumps('explicit'),
            samples=65536, seed=17,
        )
        parsed = tomllib.loads(card)
        self.assertEqual(parsed['task_queue'][0]['stop_condition']['max_samples'], 65536)
        self.assertEqual(parsed['evaluator']['command'], ['/path with spaces/evaluator'])
        self.assertEqual(parsed['target']['components'], dict(zip(COMPONENTS, [1., 2., 3.])))

    def test_explicit_points_cover_zero_one_and_two_dimensions(self):
        descriptor={'domain':{'discrete':{'branches':[
            {'index':i,'domain':{'rectangular':{'continuous_dims':d}}}
            for i,d in enumerate([1,2,0])]}}}
        points=points_for(descriptor)
        self.assertEqual([len(p['continuous']) for p in points],[0,2,1,1,2,0])

    def test_bad_estimates_do_not_pass_the_reference_gate(self):
        ref=references()['triangle']
        rows=[dict(component=c,value=v,uncertainty=0.) for c,v in zip(COMPONENTS,ref)]
        self.assertTrue(all(r['passed'] for r in assess(rows,ref)))
        rows[0]['value']=0.
        self.assertFalse(assess(rows,ref)[0]['passed'])
        rows[0]['uncertainty']=float('nan')
        with self.assertRaises(ValueError): assess(rows,ref)

    def test_missing_laurent_component_is_an_error(self):
        with self.assertRaises(ValueError): assess([],references()['mixed'])


if __name__=='__main__': unittest.main()
