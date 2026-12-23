from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import generate_ground_effect_spells as GEN


def row(*slots):
    record = [0] * GEN.SPELL_FIELDS
    for i, (effect, aura, a, b, trigger) in enumerate(slots):
        record[GEN.FIELDS["effect_start"] + i] = effect
        record[GEN.FIELDS["effect_aura_start"] + i] = aura
        record[GEN.TARGET_A_START + i] = a
        record[GEN.TARGET_B_START + i] = b
        record[GEN.TRIGGER_START + i] = trigger
    return tuple(record)


class GroundEffectClassificationTests(unittest.TestCase):
    def test_explicit_persistent_enemy_area_damage_and_control(self):
        rows = {
            1: row((27, 3, 28, 0, 0)),
            2: row((27, 33, 18, 16, 0)),
            3: row((27, 53, 18, 28, 0)),
            4: row((27, 8, 18, 29, 0)),
            5: row((2, 0, 16, 0, 0)),  # direct hit, not a persistent area
            6: row((27, 4, 28, 0, 0)),  # script-only dummy, unknown
            7: row((27, 3, 18, 0, 0)),  # ambiguous target selector, unknown
            8: row((27, 3, 28, 31, 0)), # explicit ally B wins
        }
        self.assertEqual(GEN.classify(rows), ([1, 2, 3], [4, 8]))

    def test_exact_periodic_ground_and_channel_target_triggers(self):
        rows = {
            1: row((27, 4, 28, 0, 0), (6, 23, 1, 0, 2)),
            2: row((2, 0, 76, 16, 0)),
            3: row((27, 4, 28, 0, 0), (6, 23, 1, 0, 4)),
            4: row((2, 0, 1, 0, 0)),  # no channel ground destination
            5: row((27, 23, 28, 0, 6)),
            6: row((2, 0, 18, 16, 0)),
            7: row((27, 23, 28, 0, 123456)),  # missing trigger
            8: row((27, 4, 18, 29, 0), (6, 23, 1, 0, 2)),
        }
        self.assertEqual(GEN.classify(rows), ([1, 5], [8]))


if __name__ == "__main__":
    unittest.main()
