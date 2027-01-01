(injected, prefix) => {
    const references = new Map();
    injected._lastAriaSnapshotForQuery = { info: references };
    const body = injected.document.body;
    if (!body)
        return { elements: [], truncated: false };

    const { root, info } = injected.utils.generateAriaTree(body, { mode: "ai" });
    const elements = [];
    const pending = [root];
    const sensitiveValues = new Set();
    for (const { element } of info.values()) {
        if (element instanceof HTMLInputElement && element.type === "password" && element.value)
            sensitiveValues.add(element.value);
    }

    // The accessible tree can also contain field values, URLs and internal
    // state. Send only the allowlisted fields below.
    const passwords = Array.from(sensitiveValues);
    const maxElements = 150;
    const maxNameLength = 200;
    let truncated = false;
    while (pending.length) {
        const node = pending.pop();
        if (typeof node === "string")
            continue;
        const entry = info.get(node.ref);
        const password = entry?.element instanceof HTMLInputElement && entry.element.type === "password";
        if ((node.role !== "fragment" && node.role !== "generic") || password || (entry && node.name)) {
            if (elements.length === maxElements) {
                truncated = true;
                break;
            }
            const element = { role: password ? "textbox" : node.role };
            const name = password
                ? injected.utils.getElementAccessibleNameText(entry.element, false)
                : node.name;
            if (name && name.length <= maxNameLength && !passwords.some(value => name.includes(value)))
                element.name = name;
            if (entry) {
                const reference = prefix + elements.length;
                references.set(reference, { element: entry.element });
                element.selector = "aria-ref=" + reference;
            }
            if (node.disabled)
                element.disabled = true;
            if (node.level)
                element.level = node.level;
            elements.push(element);
        }
        for (let i = node.children.length - 1; i >= 0; i--)
            pending.push(node.children[i]);
    }
    return { elements, truncated };
}
