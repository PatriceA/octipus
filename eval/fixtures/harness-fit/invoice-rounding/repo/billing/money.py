"""Rounding and splitting of cent amounts."""

from decimal import Decimal


def round_cents(value):
    """`value` in cents as an int."""
    return int(round(Decimal(value)))


def split(amount, weights):
    """Split `amount` cents over `weights`, one share per weight."""
    total = sum(weights)
    shares = [amount * weight // total for weight in weights]
    left = amount - sum(shares)
    for index in range(left):
        shares[index] += 1
    return shares
