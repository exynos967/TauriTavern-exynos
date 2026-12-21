export type LazyInlineDrawerOptions = {
    container: HTMLElement;
    id: string;
    className: string;
    title: string;
    tagName?: 'div' | 'section';
    headerClassName?: string;
    titleClassName?: string;
    iconClass?: string;
    bindKeyboard?: boolean;
    onExpand: (elements: { shell: HTMLElement; content: HTMLElement }) => void | Promise<void>;
    onError: (error: unknown) => void;
};

export function mountLazyInlineDrawer(options: LazyInlineDrawerOptions): void {
    const shell = document.createElement(options.tagName ?? 'div');
    shell.id = options.id;
    shell.className = options.className;

    const drawer = document.createElement('div');
    drawer.className = 'inline-drawer';

    const header = document.createElement('div');
    header.className = options.headerClassName
        ? `inline-drawer-toggle inline-drawer-header ${options.headerClassName}`
        : 'inline-drawer-toggle inline-drawer-header';

    const bold = document.createElement('b');
    bold.textContent = options.title;
    const headingNodes: Node[] = [];
    if (options.iconClass) {
        const icon = document.createElement('i');
        icon.className = options.iconClass;
        icon.setAttribute('aria-hidden', 'true');
        headingNodes.push(icon);
    }
    headingNodes.push(bold);
    if (options.titleClassName) {
        const wrapper = document.createElement('span');
        wrapper.className = options.titleClassName;
        wrapper.append(...headingNodes);
        header.append(wrapper);
    } else {
        header.append(...headingNodes);
    }

    const chevron = document.createElement('div');
    chevron.className = 'inline-drawer-icon fa-solid fa-circle-chevron-down down';
    header.append(chevron);

    const content = document.createElement('div');
    content.className = 'inline-drawer-content';
    drawer.append(header, content);
    shell.appendChild(drawer);
    options.container.appendChild(shell);

    let loading: Promise<void> | null = null;
    const expand = () => {
        if (loading) {
            return;
        }
        loading = (async () => {
            await options.onExpand({ shell, content });
        })().catch((error: unknown) => {
            loading = null;
            options.onError(error);
        });
    };

    header.addEventListener('click', expand, { once: true });
    if (options.bindKeyboard) {
        header.addEventListener('keydown', (event: KeyboardEvent) => {
            if (event.key === 'Enter' || event.key === ' ') {
                expand();
            }
        });
    }
}

export function openInlineDrawerOnNextFrame(root: ParentNode, selector: string): number {
    return requestAnimationFrame(() => {
        const content = root.querySelector(`${selector} .inline-drawer-content`);
        const icon = root.querySelector(`${selector} .inline-drawer-icon`);
        if (content instanceof HTMLElement) {
            content.style.display = 'block';
        }
        if (icon instanceof HTMLElement) {
            icon.classList.remove('down', 'fa-circle-chevron-down');
            icon.classList.add('up', 'fa-circle-chevron-up');
        }
    });
}
