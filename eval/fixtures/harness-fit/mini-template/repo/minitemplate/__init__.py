from .errors import TemplateError
from .parser import parse

__all__ = ["TemplateError", "render"]


def render(text, values):
    return parse(text).render(dict(values))
