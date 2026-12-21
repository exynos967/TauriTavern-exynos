/* eslint-disable @typescript-eslint/no-explicit-any */
import { requireMethods } from '../shared/contract-utils';

export type EngineOptions = {
    engine: {
        listBooks: () => Promise<any[]>; listEntries: (book: string) => Promise<any[]>; getEntry: (...args: any[]) => Promise<any>;
        updateEntryL1: (options: any) => Promise<any>; syncBookVectors: (options: any) => Promise<any>; syncBookGraph: (book: string) => Promise<any>;
        listCatalog: (options?: any) => Promise<any>; search: (options: any) => Promise<any>; readEntries: (entries: any[]) => Promise<any>;
    };
    state: {
        listStates: (key: string) => Promise<any[]>; getState: (key: string, id: string) => Promise<any>; commitState: (options: any) => Promise<any>;
        pruneUnreachableStates: (options: any) => Promise<any>; getGlobalVariables: () => Promise<any>; setGlobalVariables: (value: any) => Promise<any>;
        resolveCurrentWorkspaceKey: () => Promise<string>;
    };
    initialBook?: string;
};

export function validateWorldInfoEngineBoundary(value: unknown): asserts value is EngineOptions {
    if (!value || typeof value !== 'object') throw new Error('World Info Engine options are required');
    const options = value as Record<string, unknown>;
    requireMethods(options.engine, ['listBooks', 'listEntries', 'getEntry', 'updateEntryL1', 'syncBookVectors', 'syncBookGraph', 'listCatalog', 'search', 'readEntries'], 'worldInfo.engine');
    requireMethods(options.state, ['listStates', 'getState', 'commitState', 'pruneUnreachableStates', 'getGlobalVariables', 'setGlobalVariables', 'resolveCurrentWorkspaceKey'], 'chat.state');
}
