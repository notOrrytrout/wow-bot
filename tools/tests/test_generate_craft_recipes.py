import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from generate_craft_recipes import recipe_parts


class RecipeShapeTests(unittest.TestCase):
    def setUp(self):
        self.spell = [0] * 234
        for column, value in {68: 0xFFFFFFFF, 71: 24, 86: 1, 52: 10, 60: 2, 107: 20}.items():
            self.spell[column] = value

    def parts(self):
        return recipe_parts(tuple(self.spell), {10, 20, 30}, {42}, {3})

    def test_proven_stock_shape_and_duplicate_reagent_slots(self):
        self.spell[53], self.spell[61] = 10, 2
        self.spell[50], self.spell[222], self.spell[18] = 30, 42, 3
        self.assertEqual(self.parts(), (20, {10: 4}, (30,), (42,), 3))

    def test_unknown_destructive_non_self_and_extra_effects_fail_closed(self):
        for field, bad in [
            (72, 90), (71, 99), (71, 157), (86, 6), (16, 16),
            (107, 99), (107, 10), (52, 99), (60, 0), (50, 999),
            (222, 999), (18, 999), (116, 999),
        ]:
            with self.subTest(field=field, bad=bad):
                valid, self.spell[field] = self.spell[field], bad
                self.assertIsNone(self.parts())
                self.spell[field] = valid


if __name__ == "__main__":
    unittest.main()
