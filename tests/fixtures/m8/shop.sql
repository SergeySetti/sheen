-- MySQL dump 10.13  Distrib 8.0.36, for Linux (x86_64)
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
INSERT INTO `users` VALUES (1,'Олена \'О\'',30,10.50,12345678901234567890.0123456789,00042,_binary '',0x89504E47,'a','2024-01-02 03:04:05'),(18446744073709551615,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'b;',NULL),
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
