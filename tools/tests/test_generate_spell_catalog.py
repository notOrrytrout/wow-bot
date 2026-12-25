import importlib.util
from pathlib import Path
import sys
import struct
import tempfile
import unittest


MODULE_PATH = Path(__file__).resolve().parents[1] / "generate_spell_catalog.py"
sys.path.insert(0, str(MODULE_PATH.parent))
SPEC = importlib.util.spec_from_file_location("generate_spell_catalog", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
GENERATOR = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GENERATOR)
from test_dbc import make_wdbc


class AttackSpellClassificationTests(unittest.TestCase):
    def row_with_effects(self, effects):
        row = [0] * GENERATOR.SPELL_FIELDS
        for index, (effect, aura) in enumerate(effects):
            row[GENERATOR.FIELDS["effect_start"] + index] = effect
            row[GENERATOR.FIELDS["effect_aura_start"] + index] = aura
        return tuple(row)

    def test_direct_damage_is_offensive(self):
        row = self.row_with_effects([(1, 0), (0, 0), (0, 0)])

        self.assertEqual(GENERATOR.attack_spell_flags(row), (True, False, True))

    def test_periodic_damage_and_leech_are_offensive_damage_over_time(self):
        for aura in (GENERATOR.SPELL_AURA_PERIODIC_DAMAGE, GENERATOR.SPELL_AURA_PERIODIC_LEECH):
            with self.subTest(aura=aura):
                row = self.row_with_effects(
                    [(GENERATOR.SPELL_EFFECT_APPLY_AURA, aura), (0, 0), (0, 0)]
                )

                self.assertEqual(GENERATOR.attack_spell_flags(row), (True, True, False))

    def test_direct_and_periodic_spell_preserves_both_effect_types(self):
        row = self.row_with_effects([(2, 0), (GENERATOR.SPELL_EFFECT_APPLY_AURA, GENERATOR.SPELL_AURA_PERIODIC_DAMAGE)])
        self.assertEqual(GENERATOR.attack_spell_flags(row), (True, True, True))

    def test_non_damage_aura_is_not_offensive(self):
        row = self.row_with_effects([(GENERATOR.SPELL_EFFECT_APPLY_AURA, 4), (0, 0), (0, 0)])

        self.assertEqual(GENERATOR.attack_spell_flags(row), (False, False, False))

    def test_pet_lifecycle_effect_cannot_become_offensive(self):
        row = self.row_with_effects(
            [(1, 0), (min(GENERATOR.PET_LIFECYCLE_EFFECTS), 0), (0, 0)]
        )

        self.assertEqual(GENERATOR.attack_spell_flags(row), (False, False, False))


class CatalogueBuildTests(unittest.TestCase):
    def fixture(self, root):
        spell = [0] * GENERATOR.SPELL_FIELDS
        spell[0] = 7
        spell[GENERATOR.FIELDS["name_offset"]] = 1
        spell[GENERATOR.FIELDS["range_index"]] = 5
        root.joinpath("Spell.dbc").write_bytes(make_wdbc([spell], len(spell), strings=b"\0Fixture spell\0"))
        twenty_yards = struct.unpack("<I", struct.pack("<f", 20.0))[0]
        root.joinpath("SpellRange.dbc").write_bytes(make_wdbc([(5, 0, 0, twenty_yards, 0, 0)], 6))
        root.joinpath("SkillLineAbility.dbc").write_bytes(make_wdbc([(1, 0, 7, 0, 1)], 5))
        for table, fields in {
            "SpellCastTimes": 2, "SpellDuration": 2, "SpellRuneCost": 5, "Talent": 9,
            "TalentTab": 21, "Item": 7, "SpellShapeshiftForm": 23,
        }.items():
            root.joinpath(table + ".dbc").write_bytes(make_wdbc([], fields))

    def test_complete_generation_reads_skill_and_numeric_ranges(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.fixture(root)
            catalog = GENERATOR.generate(root)
            self.assertEqual(len(catalog["spells"]), 1)
            self.assertEqual(catalog["spells"][0]["name"], "Fixture spell")
            self.assertEqual(catalog["spells"][0]["classes"], [1])
            self.assertEqual(catalog["spells"][0]["range"]["hostile_max"], 20.0)

    def test_auxiliary_table_must_have_required_columns_and_unique_ids(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            self.fixture(root)
            path = root / "SpellRange.dbc"
            path.write_bytes(make_wdbc([(5,)], 1))
            with self.assertRaisesRegex(ValueError, "SpellRange.dbc.*unsupported record layout"):
                GENERATOR.generate(root)
            row = (5, 0, 0, 0, 0, 0)
            path.write_bytes(make_wdbc([row, row], len(row)))
            with self.assertRaisesRegex(ValueError, "SpellRange.dbc has duplicate record ID 5"):
                GENERATOR.generate(root)


if __name__ == "__main__":
    unittest.main()
