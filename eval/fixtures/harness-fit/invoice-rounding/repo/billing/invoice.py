from dataclasses import dataclass, field
from decimal import Decimal

from .money import round_cents, split


@dataclass
class Line:
    text: str
    quantity: Decimal
    unit_price: int
    tax_rate: Decimal = Decimal("0.19")

    @property
    def net(self):
        return round_cents(self.quantity * self.unit_price)


@dataclass
class Invoice:
    lines: list = field(default_factory=list)
    discount: int = 0

    @property
    def net(self):
        """The sum of the lines before the discount."""
        return sum(line.net for line in self.lines)

    def discounted_nets(self):
        """The net of every line after its share of the discount."""
        nets = [line.net for line in self.lines]
        if not self.discount:
            return nets
        if self.discount < 0 or self.discount > sum(nets):
            raise ValueError("discount outside the invoice net")
        shares = split(self.discount, nets)
        return [net - share for net, share in zip(nets, shares)]

    def taxes(self):
        """Tax per rate: `{rate: cents}`."""
        out = {}
        for line, net in zip(self.lines, self.discounted_nets()):
            out[line.tax_rate] = out.get(line.tax_rate, 0) + round_cents(net * line.tax_rate)
        return out

    @property
    def total(self):
        return sum(self.discounted_nets()) + sum(self.taxes().values())
