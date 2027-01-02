export function coded(code, message, Base = Error) {
  const error = new Base(message);
  error.code = code;
  return error;
}

export const disposedError = () => coded('ERR_INVALID_STATE', 'The module graph is disposed');
