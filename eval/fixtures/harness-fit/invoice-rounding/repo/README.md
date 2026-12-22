# billing

Totals for an invoice. All amounts are integer cents; no float ever reaches the
result.

Rules, in this order:

1. A line's net is `quantity * unit_price`. `quantity` is a `Decimal` (2.5
   hours is allowed). The net is rounded to whole cents, half away from zero.
2. An invoice discount is a fixed amount in cents. It is spread over the lines
   in proportion to their net. Each share is rounded down, and the cents left
   over go one each to the lines with the largest cut-off fraction; on a tie the
   earlier line gets the cent. The shares always add up to the discount.
3. Tax is computed per tax rate, not per line: add the discounted nets of all
   lines with the same rate, then round the tax of that sum once, half away
   from zero.
4. `total` is discounted net plus tax.

A credit note has negative quantities. Rounding "half away from zero" makes the
credit note of an invoice exactly its negative: -0.5 cents becomes -1.

A discount larger than the invoice net, or a negative one, raises `ValueError`.
So does a discount on an invoice whose net is not positive.
