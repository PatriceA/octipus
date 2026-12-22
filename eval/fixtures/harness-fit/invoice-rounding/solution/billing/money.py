"""Rounding and splitting of cent amounts."""

from decimal import ROUND_HALF_UP, Decimal


def round_cents(value):
    """`value` in cents as an int, half away from zero."""
    return int(Decimal(value).quantize(Decimal(1), rounding=ROUND_HALF_UP))


def split(amount, weights):
    """Split `amount` cents over `weights`, one share per weight.

    The cents lost to rounding down go to the largest fractions, ties to the
    earlier weight.
    """
    total = sum(weights)
    shares = [amount * weight // total for weight in weights]
    left = amount - sum(shares)
    order = sorted(range(len(weights)), key=lambda i: -(amount * weights[i] % total))
    for index in order[:left]:
        shares[index] += 1
    return shares
