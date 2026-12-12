import { useCallback, useEffect, useRef, useState } from "react";
import { productAccessSnapshot, type ProductAccessProjection } from "./productAccess";

// Retain only the active account's most recent projection across workspace
// unmounts/remounts (for example toggling between regular chats and Security)
// so specialist lenses don't flash "Checking access…" on every visit. Any
// account switch or sign-out drops the previous entry immediately.
let cachedAccess: { ownerKey: string | null; access: ProductAccessProjection } | null = null;

function cachedForOwner(
  enabled: boolean,
  ownerKey: string | null,
): ProductAccessProjection | null {
  if (!enabled || !cachedAccess) return null;
  return cachedAccess.ownerKey === ownerKey ? cachedAccess.access : null;
}

export function resetProductAccessCache(): void {
  cachedAccess = null;
}

export function useProductAccess(enabled: boolean, ownerKey: string | null = null) {
  const initialCached = cachedForOwner(enabled, ownerKey);
  const [access, setAccess] = useState<ProductAccessProjection | null>(initialCached);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [resultOwnerKey, setResultOwnerKey] = useState(ownerKey);
  const requestGeneration = useRef(0);

  const reload = useCallback(async (preserveCached = false) => {
    const generation = ++requestGeneration.current;
    const warm = preserveCached ? cachedForOwner(true, ownerKey) : null;
    if (!preserveCached && cachedAccess?.ownerKey === ownerKey) {
      cachedAccess = null;
    }
    setResultOwnerKey(ownerKey);
    setAccess(warm);
    setLoading(true);
    setError(null);
    try {
      const next = await productAccessSnapshot();
      if (requestGeneration.current === generation) {
        cachedAccess = { ownerKey, access: next };
        setAccess(next);
      }
    } catch (reason) {
      if (requestGeneration.current === generation) setError(String(reason));
      throw reason;
    } finally {
      if (requestGeneration.current === generation) setLoading(false);
    }
  }, [ownerKey]);

  useEffect(() => {
    if (!enabled) {
      requestGeneration.current += 1;
      cachedAccess = null;
      setAccess(null);
      setLoading(false);
      setError(null);
      return;
    }

    if (cachedAccess && cachedAccess.ownerKey !== ownerKey) {
      cachedAccess = null;
    }
    void reload(true).catch(() => undefined);
    return () => {
      requestGeneration.current += 1;
    };
  }, [enabled, ownerKey, reload]);

  const ownsResult = resultOwnerKey === ownerKey;
  const resolvedAccess = ownsResult ? access : cachedForOwner(enabled, ownerKey);
  return {
    access: resolvedAccess,
    loading: enabled && (!ownsResult ? resolvedAccess === null : loading),
    error: ownsResult ? error : null,
    reload: () => reload(false),
  };
}
