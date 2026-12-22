import unittest

import contacts
from contacts.reader import read_rows


class ReaderTest(unittest.TestCase):
    def test_doubled_quotes(self):
        self.assertEqual(read_rows('"say ""hi""",b'), [['say "hi"', "b"]])

    def test_line_breaks_inside_quotes(self):
        self.assertEqual(read_rows('a,"one\ntwo"\nb,"x\r\ny"\n'), [["a", "one\ntwo"], ["b", "x\r\ny"]])

    def test_windows_line_ends(self):
        self.assertEqual(read_rows("a,b\r\nc,d\r\n\r\n"), [["a", "b"], ["c", "d"]])

    def test_empty_lines_and_empty_quoted_field(self):
        self.assertEqual(read_rows('a\n\n""\nb'), [["a"], [""], ["b"]])

    def test_spaces_and_empty_fields_are_kept(self):
        self.assertEqual(read_rows(" a , ,\n"), [[" a ", " ", ""]])

    def test_other_delimiter(self):
        self.assertEqual(read_rows('a;"b;c"', ";"), [["a", "b;c"]])

    def test_unfinished_quote_names_its_line(self):
        with self.assertRaisesRegex(ValueError, r"line 3\b"):
            read_rows('a,b\n"x\ny","open\nmore\n')


class LoadTest(unittest.TestCase):
    def test_header_names(self):
        for header in ["Name , E-Mail,TAGS", " name,MAIL ,tags", "tags,Email,name"]:
            order = [h.strip().lower() for h in header.split(",")]
            cells = {"name": "Ada", "tags": "x"}
            row = ",".join(cells.get(h, "a@b.c") for h in order)
            self.assertEqual(contacts.load(f"{header}\n{row}"), [{"name": "Ada", "email": "a@b.c", "tags": ["x"]}], header)

    def test_missing_and_extra_columns_and_short_rows(self):
        self.assertEqual(contacts.load("name,phone\nAda,1\nBob"), [
            {"name": "Ada", "email": "", "tags": []},
            {"name": "Bob", "email": "", "tags": []},
        ])
        self.assertEqual(contacts.load("name,email,tags\nAda"), [{"name": "Ada", "email": "", "tags": []}])

    def test_empty_tags_and_empty_rows(self):
        self.assertEqual(contacts.load("name,email,tags\nAda,a@b.c,; ;x;\n,,lost\n"), [
            {"name": "Ada", "email": "a@b.c", "tags": ["x"]},
        ])

    def test_same_email_is_one_contact(self):
        text = "name,email,tags\n,A@b.c,x;y\nAda,a@B.c,y;z\nEve,a@b.c,x\nBob,,x\nCy,,y\n"
        got = contacts.load(text)
        self.assertEqual([c["name"] for c in got], ["Ada", "Bob", "Cy"])
        self.assertEqual(got[0]["tags"], ["x", "y", "z"])
        self.assertEqual(got[0]["email"].lower(), "a@b.c")

    def test_nothing(self):
        self.assertEqual(contacts.load(""), [])
        self.assertEqual(contacts.load("name,email\n"), [])
