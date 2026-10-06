-- The database behind `adit --demo`.
--
-- Deliberately tiny and obviously invented: it ships inside the crate, so
-- every byte is in everyone's download, and nobody should mistake it for
-- data. It exists so that someone can see adit work before installing a
-- database server.
CREATE TABLE customers (
  id      INTEGER PRIMARY KEY,
  name    TEXT NOT NULL UNIQUE,
  city    TEXT,
  joined  TEXT NOT NULL
);
INSERT INTO customers VALUES
  (1, 'Ada',    'London',    '2026-01-02'),
  (2, 'Grace',  'New York',  '2026-01-14'),
  (3, 'Alan',   'Wilmslow',  '2026-02-03'),
  (4, 'Edsger', 'Rotterdam', '2026-02-20'),
  (5, 'Barbara','Easton',    '2026-03-11');

CREATE TABLE orders (
  id          INTEGER PRIMARY KEY,
  customer_id INTEGER NOT NULL REFERENCES customers(id),
  placed      TEXT NOT NULL,
  -- text, not REAL: the point of adit is that money survives exactly, and
  -- a float would quietly stop being an example of that
  total       TEXT NOT NULL,
  status      TEXT NOT NULL
);
INSERT INTO orders VALUES
  (1, 1, '2026-03-01', '19.99',  'shipped'),
  (2, 1, '2026-03-04', '4.50',   'shipped'),
  (3, 2, '2026-03-04', '120.00', 'pending'),
  (4, 3, '2026-03-09', '7.25',   'cancelled'),
  (5, 5, '2026-03-12', '63.10',  'pending'),
  (6, 2, '2026-03-15', '11.00',  'shipped'),
  (7, 4, '2026-03-18', '249.95', 'pending');

CREATE TABLE items (
  order_id INTEGER NOT NULL REFERENCES orders(id),
  sku      TEXT NOT NULL,
  qty      INTEGER NOT NULL,
  PRIMARY KEY (order_id, sku)
);
INSERT INTO items VALUES
  (1,'tea-001',2),(1,'mug-004',1),(2,'tea-001',1),(3,'kit-100',1),
  (4,'mug-004',1),(5,'tea-002',3),(6,'tea-001',1),(7,'kit-200',1);

CREATE INDEX orders_by_customer ON orders(customer_id);
CREATE VIEW pending AS
  SELECT o.id, c.name, o.total
  FROM orders o JOIN customers c ON c.id = o.customer_id
  WHERE o.status = 'pending';
