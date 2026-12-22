import { createContext, useContext } from 'react';

export const ChatWindowHeader = createContext<HTMLDivElement | null>(null);
export const useChatWindowHeader = () => useContext(ChatWindowHeader);

export const ChatWindowVisibility = createContext(true);
export const useChatWindowVisible = () => useContext(ChatWindowVisibility);
