"""Offline tests for the J2000 to WGSL catalogue conversion."""

import itertools
import math
import unittest

import sky_stars


class SkyStarsTest(unittest.TestCase):
    def test_polaris_and_orions_belt(self):
        x, y, z = sky_stars.centre({"RA": "02h 31m 48.7s", "Dec": "+89° 15′ 51″"})
        self.assertAlmostEqual(math.hypot(x, y, z), 1.0)
        self.assertAlmostEqual(z, 0.9999175)
        # Mintaka tests the negative sign on a zero-degree declination.
        x, y, z = sky_stars.centre({"RA": "05h 32m 00.4s", "Dec": "-00° 17′ 57″"})
        self.assertAlmostEqual(x, 0.1218388)
        self.assertAlmostEqual(y, 0.9925362)
        self.assertAlmostEqual(z, -0.0052214)

    def test_halo_is_visible_across_grid_edges(self):
        for axis in (0.125, -0.375, 0.625):
            point = (axis, -0.125, math.sqrt(1 - axis * axis - 0.125**2))
            keys = set(sky_stars.cells(point))
            self.assertGreaterEqual(len(keys), 4)
            for offset in itertools.product((-0.015, 0, 0.015), repeat=3):
                x, y, z = [int((p + t) * 4 + 4.5) for p, t in zip(point, offset)]
                self.assertIn(x + 9 * y + 81 * z, keys)


if __name__ == "__main__":
    unittest.main()
