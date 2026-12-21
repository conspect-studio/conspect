import { createContext } from 'react';

/** Only a confirmed no-auth deployment may use local preview without the issuer. */
export const AuthRequired = createContext(true);
