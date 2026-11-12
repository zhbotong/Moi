import { useRef, useSyncExternalStore } from 'react';
import { Button } from './Button';
import { Modal } from './Modal';
import { getConfirmState, settleConfirm, subscribeConfirm } from './confirmCore';

export { confirm, type ConfirmOptions } from './confirmCore';

export function ConfirmHost() {
  const s = useSyncExternalStore(subscribeConfirm, getConfirmState);
  const okRef = useRef<HTMLButtonElement>(null);
  const cancelRef = useRef<HTMLButtonElement>(null);
  const { opts } = s;
  return (
    <Modal
      open={s.open}
      onClose={() => settleConfirm(false)}
      width={400}
      role="alertdialog"
      title={opts.title}
      description={opts.description}
      initialFocus={opts.danger ? cancelRef : okRef}
      footer={
        <>
          <Button ref={cancelRef} variant="ghost" onClick={() => settleConfirm(false)}>
            {opts.cancelText ?? '取消'}
          </Button>
          <Button ref={okRef} variant={opts.danger ? 'danger' : 'primary'} onClick={() => settleConfirm(true)}>
            {opts.confirmText ?? '确认'}
          </Button>
        </>
      }
    />
  );
}
