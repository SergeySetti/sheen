#!/usr/bin/env python3
"""Writes the M8 fixtures (MySQL dumps) to tests/fixtures/m8/.

All values are made up. The files are small and committed, so CI needs no Python: run this
only to change the fixtures, then run parity_m8.py.

    python tests/gen/gen_m8.py
"""

from __future__ import annotations

import random
from pathlib import Path

OUT = Path(__file__).resolve().parents[1] / "fixtures" / "m8"

FIRST = ["Олена", "Іван", "Марія", "O'Neil", 'Анна "Аня"', "Back\\slash", "new\nline", "tab\tbed", "a;b", "(x), (y)"]
LAST = ["Коваль", "Бондар", "Мельник", "VALUES", "INSERT INTO `other` VALUES", "--", "/* c */", ""]


def quote(s: str, doubled: bool) -> str:
    s = s.replace("\\", "\\\\").replace("\n", "\\n").replace("\t", "\\t")
    return "'" + s.replace("'", "''" if doubled else "\\'").replace('"', '\\"') + "'"


def person() -> str:
    """One row per statement and no CREATE TABLE, as mysqldump_person_to_sqlite.py expects."""
    r = random.Random(8)
    out = ["-- made-up data\n"]
    for i in range(1, 301):
        q = lambda s: quote(s, r.random() < 0.5)
        phone = f"'0{r.randrange(10**8, 10**9)}'" if r.random() < 0.8 else "NULL"
        row = [str(i), q(r.choice(FIRST)), q(""), q(r.choice(LAST)), q(r.choice(["", "менеджер"])),
               phone, str(r.randrange(-5, 500)), str(r.randrange(2))]
        if i in (50, 200):
            row.pop()  # one value short
        out.append(f"INSERT INTO `person` VALUES\n({', '.join(row)});\n")
    return "".join(out)


SHOP = r"""-- MySQL dump 10.13  Distrib 8.0.36, for Linux (x86_64)
--
-- Host: localhost    Database: shop
-- ------------------------------------------------------
/*!40101 SET NAMES utf8mb4 */;

DROP TABLE IF EXISTS `users`;
CREATE TABLE `users` (
  `id` bigint unsigned NOT NULL AUTO_INCREMENT,
  `name` varchar(100) COLLATE utf8mb4_unicode_ci DEFAULT NULL COMMENT 'full; "name", (as is)',
  `age` tinyint DEFAULT NULL,
  `balance` decimal(10,2) DEFAULT '0.00',
  `exact` decimal(30,10) DEFAULT NULL,
  `zip` int(5) unsigned zerofill DEFAULT NULL,
  `active` bit(1) DEFAULT b'1',
  `avatar` blob,
  `kind` enum('a','b;') DEFAULT 'a',
  `created` datetime DEFAULT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `name` (`name`),
  CONSTRAINT `c` CHECK ((`age` > 0))
) ENGINE=InnoDB AUTO_INCREMENT=5 DEFAULT CHARSET=utf8mb4;

LOCK TABLES `users` WRITE;
INSERT INTO `users` VALUES (1,'Олена \'О\'',30,10.50,12345678901234567890.0123456789,00042,_binary 'BIT_ONE',0x89504E47,'a','2024-01-02 03:04:05'),(18446744073709551615,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'b;',NULL),
(3,'old',300,1,1,1,b'0','','a',NULL),
(4,'bad','x',1,1,1,0,'','a',NULL);
INSERT INTO `users` (`name`, `id`) VALUES ('by name',5) ON DUPLICATE KEY UPDATE `name`='(6)';
UNLOCK TABLES;

DELIMITER ;;
CREATE TRIGGER `log` AFTER INSERT ON `users` FOR EACH ROW BEGIN INSERT INTO `users` VALUES (99); END ;;
DELIMITER ;

CREATE TABLE `empty` (`id` int NOT NULL, `note` text);
CREATE TABLE `orders` (`id` int NOT NULL, `user` bigint unsigned, `total` double);
INSERT INTO `orders` VALUES (1,1,9.99),(2,1,1e3),(3,NULL,-0.5);

CREATE DATABASE `archive`;
USE `archive`;
CREATE TABLE `orders` (`id` int NOT NULL);
INSERT INTO `orders` VALUES (7);
""".replace("BIT_ONE", "\x01")


def main() -> None:
    OUT.mkdir(parents=True, exist_ok=True)
    (OUT / "person.sql").write_bytes(person().encode())
    (OUT / "shop.sql").write_bytes(SHOP.encode())
    # Without a word about its encoding.
    old = "INSERT INTO `t` VALUES (1,'Привет, мир'),(2,'Добрый день, как ваши дела');\n" * 20
    (OUT / "cp1251.sql").write_bytes(old.encode("cp1251"))


if __name__ == "__main__":
    main()
