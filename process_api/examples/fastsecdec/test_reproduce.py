"""Small guards for the scientific reproduction driver; full execution is separate."""
import unittest
from reproduce import assess, points_for, references, COMPONENTS


class ReproductionTests(unittest.TestCase):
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
