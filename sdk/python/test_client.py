import os
import sqlite3
import unittest

from nexusdb import Connection, DatabaseError, _decode, _encode


class ClientTests(unittest.TestCase):
    def test_round_trip_parameter_types(self):
        for value in (None, True, -(2**63), 2**63 - 1, 1.75, "ä", b"\x00\xff"):
            self.assertEqual(_decode(_encode(value)), value)
        with self.assertRaises(ValueError):
            _encode(2**63)

    @unittest.skipUnless(os.environ.get("NEXUS_SDK_PORT"), "requires a running NexusDB server")
    def test_database(self):
        with Connection(port=int(os.environ["NEXUS_SDK_PORT"])) as client:
            client.execute("CREATE TABLE py_sdk (id BIGINT PRIMARY KEY, name TEXT)")
            client.execute("BEGIN")
            client.execute("INSERT INTO py_sdk VALUES ($1, $2)", (2**63 - 1, "don't split"))
            client.execute("COMMIT")
            self.assertEqual(client.execute("SELECT * FROM py_sdk WHERE id = $1", (2**63 - 1,))["rows"], [[2**63 - 1, "don't split"]])
            with self.assertRaises(DatabaseError) as error:
                client.execute("INSERT INTO py_sdk VALUES ($1, $2)", (2**63 - 1, "duplicate"))
            self.assertEqual(error.exception.code, "23000")
            self.assertGreater(client.status()["commits"], 0)
            client.execute("DROP TABLE py_sdk")

    @unittest.skipUnless(os.environ.get("NEXUS_SDK_PORT"), "requires a running NexusDB server")
    def test_differential_sql(self):
        reference = sqlite3.connect(":memory:")
        self.addCleanup(reference.close)
        with Connection(port=int(os.environ["NEXUS_SDK_PORT"])) as client:
            for sql in (
                "CREATE TABLE py_diff (id INTEGER PRIMARY KEY, category TEXT, amount INTEGER)",
                "INSERT INTO py_diff VALUES (1,'a',3), (2,'a',NULL), (3,'b',7), (4,NULL,4)",
                "UPDATE py_diff SET amount=amount+2 WHERE id IN (1,3)",
                "DELETE FROM py_diff WHERE id=4",
            ):
                reference.execute(sql)
                client.execute(sql)
            for sql in (
                "SELECT id, amount FROM py_diff WHERE amount BETWEEN 1 AND 7 ORDER BY id",
                "SELECT category, COUNT(*), SUM(amount), AVG(amount) FROM py_diff GROUP BY category ORDER BY category",
                "SELECT id FROM py_diff UNION SELECT 2 ORDER BY id DESC LIMIT 2",
                "SELECT id FROM py_diff WHERE amount NOT IN (1,NULL) ORDER BY id",
            ):
                self.assertEqual(client.execute(sql)["rows"], [list(row) for row in reference.execute(sql)])
            client.execute("DROP TABLE py_diff")


if __name__ == "__main__":
    unittest.main()
