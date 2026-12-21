import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import { validateWorldInfoEngineBoundary, type EngineOptions } from './WorldInfoEngineContract';
import { WorldInfoTab } from './WorldInfoTab';
import { ChatStateTab } from './ChatStateTab';

export function WorldInfoEngineApp({ options }: { options: EngineOptions }) {
    const [tab, setTab] = useState<'world' | 'state'>('world');
    return <main className="tt-wie"><nav><button onClick={() => setTab('world')}>World Info Engine</button><button onClick={() => setTab('state')}>Branch State</button></nav>{tab === 'world' ? <WorldInfoTab {...options} /> : <ChatStateTab {...options} />}</main>;
}

export function mountTauriTavernWorldInfoEngineApp(mount: unknown, options: unknown) {
    if (!(mount instanceof HTMLElement)) throw new Error('World Info Engine mount element is required');
    validateWorldInfoEngineBoundary(options);
    const root = createRoot(mount);
    root.render(<WorldInfoEngineApp options={options} />);
    return { unmount: () => root.unmount() };
}
