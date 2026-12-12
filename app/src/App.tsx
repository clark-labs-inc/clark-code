import { lazy, Suspense, useEffect, useState } from "react";
import { AnimatePresence, useReducedMotion } from "motion/react";
import * as m from "motion/react-m";
import { useSessionStore } from "./store/sessionStore";
import { useWindowFileDropGuard } from "./lib/attachmentSources";
import { useHotkeys } from "./lib/hotkeys";
import { FADE, accessibleMotion } from "./lib/motion";
import { useTextSize } from "./lib/useTextSize";
import { useAppearance } from "./lib/useAppearance";
import { useAppVersion } from "./lib/appInfo";
import { SignInScreen } from "./surfaces/SignInScreen";
import { ProductMark } from "./surfaces/ProductMark";
import { UpdateStatus } from "./surfaces/UpdateStatus";
import {
  ClarkToaster,
  NoticeToast,
  TextSizeToast,
  WarningToast,
} from "./surfaces/Toast";
import { productModule } from "./product/productModule";

const AuthenticatedWorkspace = lazy(() => import("./AuthenticatedWorkspace"));

function WorkspaceLoadingScreen() {
  return (
    <div
      role="status"
      aria-live="polite"
      className="fade-in grid h-screen w-screen place-items-center bg-bg text-ink"
    >
      <div className="flex flex-col items-center gap-3 text-center">
        <div className="breathe">
          <ProductMark size={44} className="rounded-xl" />
        </div>
        <p className="text-xs font-medium text-ink-muted">Opening workspace…</p>
      </div>
    </div>
  );
}

function AppVersionBadge() {
  const version = useAppVersion();
  const product = productModule();
  if (!version) return null;

  return (
    <span
      aria-label={`${product.branding.name} version ${version}`}
      className="pointer-events-none fixed bottom-2 right-3 z-10 font-mono text-xs tabular-nums text-ink-faint"
    >
      v{version}
    </span>
  );
}

export default function App() {
  const product = productModule();
  const init = useSessionStore((s) => s.init);
  const auth = useSessionStore((s) => s.auth);
  const addFiles = useSessionStore((s) => s.addFiles);
  const { textSize, setTextSize, increaseTextSize, decreaseTextSize, resetTextSize } = useTextSize();
  const {
    dark,
    toggleTheme,
    colorblind,
    toggleColorblind,
    interfaceContrast,
    setInterfaceContrast,
  } = useAppearance();
  const [textSizeToastSignal, setTextSizeToastSignal] = useState(0);
  const reduceMotion = useReducedMotion();

  const runTextSizeShortcut = (action: () => void) => {
    action();
    setTextSizeToastSignal((signal) => signal + 1);
  };

  useHotkeys([
    // KeyboardEvent.key varies between "+" and "=" across layouts/keypads.
    { key: "+", mod: true, shift: true, allowInInput: true, run: () => runTextSizeShortcut(increaseTextSize) },
    { key: "+", mod: true, allowInInput: true, run: () => runTextSizeShortcut(increaseTextSize) },
    { key: "=", mod: true, shift: true, allowInInput: true, run: () => runTextSizeShortcut(increaseTextSize) },
    { key: "=", mod: true, allowInInput: true, run: () => runTextSizeShortcut(increaseTextSize) },
    { key: "-", mod: true, allowInInput: true, run: () => runTextSizeShortcut(decreaseTextSize) },
    { key: "0", mod: true, allowInInput: true, run: () => runTextSizeShortcut(resetTextSize) },
  ]);

  useEffect(() => {
    void init();
  }, [init]);

  // File drops land on the composer when it's open; anywhere else in the
  // window they still attach (and never navigate the webview away). On the
  // sign-in screen they're only swallowed, not attached.
  useWindowFileDropGuard(auth || !product.authRequired ? (files) => void addFiles(files) : undefined);

  const showSignIn = !auth && product.authRequired;

  return (
    <>
      <AnimatePresence mode="wait" initial={false}>
        {showSignIn ? (
          <m.div
            key="sign-in"
            {...accessibleMotion(FADE, reduceMotion)}
            className="h-screen w-screen"
          >
            <SignInScreen />
            <AppVersionBadge />
          </m.div>
        ) : (
          <m.div
            key="workspace"
            {...accessibleMotion(FADE, reduceMotion)}
            className="h-screen w-screen"
          >
            <Suspense fallback={<WorkspaceLoadingScreen />}>
              <AuthenticatedWorkspace
                textSize={textSize}
                onTextSizeChange={setTextSize}
                dark={dark}
                onToggleTheme={toggleTheme}
                colorblind={colorblind}
                onToggleColorblind={toggleColorblind}
                interfaceContrast={interfaceContrast}
                onInterfaceContrastChange={setInterfaceContrast}
              />
            </Suspense>
          </m.div>
        )}
      </AnimatePresence>
      <UpdateStatus />
      <ClarkToaster dark={dark} />
      <NoticeToast />
      {!showSignIn && <WarningToast />}
      <TextSizeToast textSize={textSize} signal={textSizeToastSignal} />
    </>
  );
}
