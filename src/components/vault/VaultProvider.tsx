import React, { createContext, useCallback, useContext, useMemo, useState, useEffect, ReactNode } from 'react';
import { invoke } from '@tauri-apps/api/core';
import VaultInitDialog from './VaultInitDialog';
import VaultUnlockDialog from './VaultUnlockDialog';
import { flushCopiedSecret } from '../../lib/copiedSecret';

/** True if the error indicates Tauri API is not available (e.g. running in a plain browser). */
function isTauriUnavailableError(error: unknown): boolean {
  const msg = typeof error === 'string' ? error : error instanceof Error ? error.message : '';
  return (
    typeof msg === 'string' &&
    (msg.includes("reading 'invoke'") ||
      msg.includes('transformCallback') ||
      msg.includes('invoke') && msg.includes('undefined'))
  );
}

interface VaultContextType {
  isVaultLocked: boolean;
  lockVault: () => Promise<void>;
  unlockVault: () => void;
}

const VaultContext = createContext<VaultContextType | undefined>(undefined);

/** Like `useVault`, but `undefined` outside a `VaultProvider` (e.g. isolated tests). */
export const useOptionalVault = () => useContext(VaultContext);

export const useVault = () => {
  const context = useContext(VaultContext);
  if (!context) {
    throw new Error('useVault must be used within VaultProvider');
  }
  return context;
};

interface VaultProviderProps {
  children: ReactNode;
}

export const VaultProvider: React.FC<VaultProviderProps> = ({ children }) => {
  const [isInitialized, setIsInitialized] = useState<boolean | null>(null);
  const [isVaultLocked, setIsVaultLocked] = useState(true);
  // Locking wipes a copied password from the clipboard, even if its dialog has closed.
  useEffect(() => {
    if (isVaultLocked) flushCopiedSecret();
  }, [isVaultLocked]);
  const [showInitDialog, setShowInitDialog] = useState(false);
  const [showUnlockDialog, setShowUnlockDialog] = useState(false);
  const [initError, setInitError] = useState<string | null>(null);

  const getErrorMessage = (error: unknown): string => {
    if (typeof error === 'string' && error.trim().length > 0) {
      return error;
    }

    if (error instanceof Error && error.message.trim().length > 0) {
      return error.message;
    }

    if (error && typeof error === 'object' && 'message' in error) {
      const message = (error as { message?: unknown }).message;
      if (typeof message === 'string' && message.trim().length > 0) {
        return message;
      }
    }

    return 'Failed to initialize security vault';
  };

  const checkVaultStatus = async () => {
    try {
      const initialized = await invoke<boolean>('is_vault_initialized');
      setIsInitialized(initialized);
      
      if (initialized) {
        const locked = await invoke<boolean>('is_vault_locked');
        setIsVaultLocked(locked);
        if (locked) {
          setShowUnlockDialog(true);
        }
      } else {
        setShowInitDialog(true);
      }
    } catch (error) {
      console.error('Failed to check vault status:', error);
      setInitError(
        isTauriUnavailableError(error)
          ? 'This app must be run in Tauri. Use: npm run tauri dev'
          : getErrorMessage(error)
      );
      setIsInitialized(null);
    }
  };

  useEffect(() => {
    checkVaultStatus();
  }, []);

  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;

    const setupListener = async () => {
      try {
        const { listen } = await import('@tauri-apps/api/event');
        if (cancelled || typeof listen !== 'function') return;
        const fn = await listen('vault-auto-locked', () => {
          setIsVaultLocked(true);
          setShowUnlockDialog(true);
        });
        if (cancelled) {
          fn();
        } else {
          unlisten = fn;
        }
      } catch {
        // Not in Tauri or event API unavailable (e.g. plain browser); ignore
      }
    };

    setupListener();

    return () => {
      cancelled = true;
      if (unlisten) {
        unlisten();
      }
    };
  }, []);

  const handleInitialized = async () => {
    setShowInitDialog(false);
    setIsInitialized(true);
    setIsVaultLocked(false);
  };

  const handleUnlocked = () => {
    setShowUnlockDialog(false);
    setIsVaultLocked(false);
  };

  /** Locks the vault and updates every consumer. Rejects if the backend lock fails. */
  const lockVault = useCallback(async () => {
    await invoke('lock_vault');
    setIsVaultLocked(true);
    setShowUnlockDialog(true);
  }, []);

  const unlockVault = useCallback(() => {
    setShowUnlockDialog(true);
  }, []);

  // Memoized so consumers that only read `isVaultLocked` (e.g. a
  // React.memo'd Sidebar) don't re-render on every VaultProvider render -
  // only when the value they actually depend on changes. Without this, a
  // fresh object literal on every render would defeat memoization
  // downstream regardless of which state actually changed.
  const contextValue = useMemo(
    () => ({ isVaultLocked, lockVault, unlockVault }),
    [isVaultLocked, lockVault, unlockVault],
  );

  if (isInitialized === null) {
    if (initError) {
      return (
        <div className="flex items-center justify-center h-screen bg-bg-root">
          <div className="text-center max-w-md">
            <div className="bg-alert/10 border border-alert/30 rounded-lg p-6 mb-4">
              <h2 className="text-alert text-lg font-bold mb-2">Vault Initialization Error</h2>
              <p className="text-gray-300 text-sm">{initError}</p>
            </div>
            <button
              onClick={() => {
                setInitError(null);
                setIsInitialized(null);
                checkVaultStatus();
              }}
              className="bg-accent hover:bg-accent/80 text-white px-6 py-2 rounded-lg text-sm font-bold transition-all"
            >
              Retry
            </button>
          </div>
        </div>
      );
    }
    
    return (
      <div className="flex items-center justify-center h-screen bg-bg-root">
        <div className="text-center">
          <div className="inline-block animate-spin rounded-full h-12 w-12 border-b-2 border-accent mb-4"></div>
          <p className="text-gray-400">Initializing security vault...</p>
        </div>
      </div>
    );
  }

  return (
    <VaultContext.Provider value={contextValue}>
      {children}
      
      {showInitDialog && (
        <VaultInitDialog onInitialized={handleInitialized} />
      )}
      
      {showUnlockDialog && (
        <VaultUnlockDialog 
          onUnlocked={handleUnlocked}
          onCancel={isInitialized ? () => setShowUnlockDialog(false) : undefined}
        />
      )}
    </VaultContext.Provider>
  );
};
