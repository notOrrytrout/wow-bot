import sys
from pathlib import Path
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from generate_gear_equip_auras import fixed_damage_auras

class EquipAuraTests(unittest.TestCase):
    def setUp(self):
        self.row = [0] * 234
        for k, v in {40:21,68:0xffffffff,71:6,74:1,80:9,86:1,95:13,110:4}.items():
            self.row[k]=v

    def test_fixed_signed_value_and_masks(self):
        self.assertEqual(fixed_damage_auras(self.row, {21}), [[4,10]])
        self.row[74]=0
        self.assertEqual(fixed_damage_auras(self.row, {21}), [[4,9]])
        self.row[110]=126
        self.assertEqual(fixed_damage_auras(self.row, {21}), [[126,9]])
        self.row[80]=0xffffffff
        self.assertEqual(fixed_damage_auras(self.row, {21}), [])

    def test_unknown_conditional_and_proc_effects_are_not_static_damage(self):
        for field, value in [(12,1),(20,1),(29,100),(34,1),(40,18),(68,2),(74,2),
                             (77,1),(86,21),(89,1),(95,79),(98,2000),(110,128),
                             (116,1234),(119,1),(72,64)]:
            with self.subTest(field=field):
                row=self.row.copy()
                row[field]=value
                self.assertEqual(fixed_damage_auras(row,{21}),[])
