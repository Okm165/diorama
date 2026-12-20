"""Each mirror anvil has one loopback port on this host, the one its harness forwards it to.

Run: python3 -I -m unittest discover -s scripts/public-ingress -p 'test_*.py'

The harness's forwards (`k8s/overlays/<ns>/harness.example.env`, `FORWARD_ANVIL_*`) are where every client on the
host reaches a raw anvil (daloc's example chain files name 127.0.0.1:30545 and 127.0.0.1:31545). The host units here
forward the same anvil for the public guard. Found 20 Dec 2026 (daloc's config audit): anvil-t's unit forwarded it
to 31546, a second port for one node, while anvil-v's used the harness's 31545; a client written against the
harness's 30545 reached nothing on a host that ran only the units. Mutation: a unit or a guard's upstream on any
other port.
"""

from __future__ import annotations

import pathlib
import re
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
HERE = ROOT / "scripts" / "public-ingress"


def harness_port(namespace: str, var: str) -> int:
    """The loopback port the harness forwards `var`'s service to."""
    text = (ROOT / "k8s" / "overlays" / namespace / "harness.example.env").read_text()
    match = re.search(rf"^{var}=(\d+):8545$", text, re.M)
    assert match, f"{namespace}'s harness forwards {var}"
    return int(match.group(1))


class ForwardPortsTest(unittest.TestCase):
    """A raw anvil's unit and its guard's upstream are on the harness's port."""

    CASES = (
        ("anvil-t", "diorama-mainnet", "FORWARD_ANVIL_T", "diorama-public-rpc-mainnet.service"),
        ("anvil-v", "diorama-venue", "FORWARD_ANVIL_V", "diorama-public-rpc-venue.service"),
    )

    def test_each_anvil_is_forwarded_where_its_harness_forwards_it(self):
        for anvil, namespace, var, guard in self.CASES:
            port = harness_port(namespace, var)
            unit = (HERE / f"{anvil}-portforward.service").read_text()
            self.assertIn(f"port-forward svc/{anvil} {port}:8545 --address 127.0.0.1", unit, anvil)
            self.assertIn(f"to 127.0.0.1:{port}", unit, f"{anvil}'s description")
            self.assertIn(f"--upstream http://127.0.0.1:{port} ", (HERE / guard).read_text(), guard)


if __name__ == "__main__":
    unittest.main()
