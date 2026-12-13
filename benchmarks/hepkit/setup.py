"""Repeatable conditional-domain samples for the replay sampler."""
import itertools
import random
import tomllib


def leaves(domain, prefix=(), probability=1.0):
    if "discrete" in domain:
        bs = domain["discrete"]["branches"]
        for b in bs:
            yield from leaves(b["domain"], (*prefix, b["index"]), probability / len(bs))
    else:
        r = domain["rectangular"]
        cards = r["discrete_cardinalities"]
        for tail in itertools.product(*(range(n) for n in cards)):
            p = probability
            for n in cards:
                p /= n
            yield list((*prefix, *tail)), r["continuous_dims"], p


def replay_fixture(domain, count=8192, seed=1729):
    """The fixed stream replay.py serves: uniform conditional branches and coordinates."""
    choices = list(leaves(domain))
    rng = random.Random(seed)
    samples = []
    # Sampling leaves by their conditional probability preserves the stated proposal.
    for _ in range(count):
        ds, dims, probability = rng.choices(choices, weights=[c[2] for c in choices])[0]
        samples.append(dict(discrete=ds, continuous=[rng.uniform(1e-7, 1-1e-7) for _ in range(dims)], sampler_weight=1/probability))
    assert {tuple(p["discrete"]) for p in samples} == {tuple(c[0]) for c in choices}
    return dict(domain=domain, samples=samples, seed=seed)


def gammaloop_revision(repo):
    return tomllib.loads((repo / "Cargo.toml").read_text())["dependencies"]["gammalooprs"]["rev"]
