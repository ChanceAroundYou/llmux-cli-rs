import unittest
from router_resources import parse_sample


class Resources(unittest.TestCase):
    def test_units_and_identity(self):
        row = parse_sample('1700000000 135 1 100 200 4 1200 50 12 100')
        self.assertEqual(row['rss_bytes'], 102400)
        self.assertEqual(row['db_bytes'], 1200)
        self.assertEqual(row['wal_bytes'], 50)
        self.assertEqual(row['pid'], 135)
        self.assertEqual(row['cpu_ticks'], 12)

    def test_reject_missing_process_or_partial_read(self):
        for sample in ['', '1 0 0 10 20 3 4 5 6 7', '1 2 3 4 5', '1 2 3 4 5 6 -1 8 9 10']:
            with self.assertRaises(ValueError):
                parse_sample(sample)
