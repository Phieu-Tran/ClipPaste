import i18n, { setLanguage } from '../i18n';
import { useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { Settings } from '../types';
import { toast } from 'sonner';
import { cmd } from '../commands';

interface UseWindowLifecycleOptions {
  searchInputRef: React.RefObject<HTMLInputElement | null>;
  debouncedFolderRefreshRef: React.MutableRefObject<() => void>;
  setSelectedClipId: React.Dispatch<React.SetStateAction<string | null>>;
  setSelectedClipIds: React.Dispatch<React.SetStateAction<Set<string>>>;
  setPreviewFolder: (folder: string | null | undefined) => void;
  setTheme: React.Dispatch<React.SetStateAction<string>>;
  setInterfaceTheme: React.Dispatch<React.SetStateAction<string>>;
  setFontFamily: React.Dispatch<React.SetStateAction<string>>;
  setUiDensity: React.Dispatch<React.SetStateAction<string>>;
  setWindowEffect: React.Dispatch<React.SetStateAction<string>>;
}

export function useWindowLifecycle(opts: UseWindowLifecycleOptions) {
  const {
    searchInputRef,
    debouncedFolderRefreshRef,
    setSelectedClipId,
    setSelectedClipIds,
    setPreviewFolder,
    setTheme,
    setInterfaceTheme,
    setFontFamily,
    setUiDensity,
    setWindowEffect,
  } = opts;

  const [windowFocusCount, setWindowFocusCount] = useState(0);
  const appWindow = getCurrentWindow();
  // Reloads the current view (folder + search + type filter). App keeps it pointed
  // at the latest closure; the listeners below subscribe once and call through it.
  const refreshCurrentFolderRef = useRef<() => void>(() => {});

  // Load initial settings + listen for settings-changed
  useEffect(() => {
    cmd
      .getSettings()
      .then((s) => {
        setTheme(s.theme);
        setInterfaceTheme(s.interface_theme);
        setFontFamily(s.font_family);
        setUiDensity(s.ui_density);
        setWindowEffect(s.mica_effect || 'clear');
        setLanguage(s.language);
      })
      .catch(console.error);

    const unlisten = listen<Settings>('settings-changed', (event) => {
      setTheme(event.payload.theme);
      setInterfaceTheme(event.payload.interface_theme);
      setFontFamily(event.payload.font_family);
      setUiDensity(event.payload.ui_density);
      setWindowEffect(event.payload.mica_effect || 'clear');
      setLanguage(event.payload.language);
    });

    return () => {
      unlisten.then((f) => f());
    };
  }, [setFontFamily, setInterfaceTheme, setTheme, setUiDensity, setWindowEffect]);

  // Auto-show search bar when window opens
  useEffect(() => {
    setTimeout(() => {
      searchInputRef.current?.focus();
    }, 100);
  }, [searchInputRef]);

  // Reset selection, reload clips, and scroll to top every time the window is shown/focused
  // Debounced to avoid spam queries on rapid Alt+Tab toggles
  const focusTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => {
    const unlisten = appWindow.listen('tauri://focus', () => {
      if (focusTimerRef.current) clearTimeout(focusTimerRef.current);
      focusTimerRef.current = setTimeout(() => {
        setSelectedClipId(null);
        setSelectedClipIds(new Set());
        // Keep selectedFolder + search — user stays in their context across window toggles
        // Search is only cleared explicitly via Esc key
        setPreviewFolder(undefined);
        setWindowFocusCount((c) => c + 1);
        // Reload the list exactly as it is configured right now: folder, search
        // text and type filter. (This used to call get_initial_state without its
        // required `limit` argument — a call that always failed — and then fell
        // back to a reload that dropped the type filter, so reopening the window
        // with e.g. "Images" selected listed every clip under an active chip.)
        refreshCurrentFolderRef.current();
        debouncedFolderRefreshRef.current();
      }, 150);
    });
    return () => {
      unlisten.then((f) => f());
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Focus search input AFTER React has rendered the cleared state
  useEffect(() => {
    if (windowFocusCount > 0) {
      searchInputRef.current?.focus();
    }
  }, [windowFocusCount, searchInputRef]);

  // Subscribe ONCE to clipboard-change — uses refs so the callback is always fresh without re-subscribing
  useEffect(() => {
    const unlistenClipboard = listen<{ clip_type?: string }>('clipboard-change', (event) => {
      refreshCurrentFolderRef.current();
      debouncedFolderRefreshRef.current();
      const type = event.payload?.clip_type || 'text';
      // i18n.t rather than useTranslation: this listener subscribes once and must
      // still follow a language switch made after it was registered.
      toast.success(i18n.t(type === 'image' ? 'toast.imageSaved' : 'toast.clipSaved'), {
        duration: 1500,
        style: { fontSize: '12px', padding: '6px 12px' },
      });
    });

    // Another program rewrote what the user just copied (backend `tamper.rs`).
    // The toast stays until dismissed: the window is usually hidden when it fires.
    const unlistenTamper = listen<{ kind: string; inserted: string }>(
      'clipboard-tamper',
      (event) => {
        const { kind, inserted } = event.payload;
        const title =
          kind === 'address_swap'
            ? i18n.t('toast.tamperAddressSwap')
            : kind === 'known_address'
              ? i18n.t('toast.tamperKnownAddress')
              : i18n.t('toast.tamperRewritten');
        toast.warning(title, {
          id: `tamper:${inserted}`,
          description: i18n.t('toast.tamperDetail', { inserted }),
          duration: Infinity,
          closeButton: true,
        });
      }
    );

    return () => {
      for (const pending of [unlistenClipboard, unlistenTamper]) {
        pending.then((unlisten) => {
          if (typeof unlisten === 'function') unlisten();
        });
      }
    };
  }, [debouncedFolderRefreshRef]);

  return {
    windowFocusCount,
    refreshCurrentFolderRef,
  };
}
