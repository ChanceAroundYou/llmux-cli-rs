import { useState } from 'react';
import { useTranslation } from 'react-i18next';
import { Plus } from 'lucide-react';
import { Dialog } from '@/components/Modal';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { routeDraft, strategies, type Strategy } from './routeStrategy';

export function AddMenu({ onCreateAlias, onCreateAggregate }: {
  onCreateAlias: (alias: string) => void;
  onCreateAggregate: (alias: string, adaptive: boolean) => void;
}) {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const [name, setName] = useState('');
  const [strategy, setStrategy] = useState<Strategy>('direct');
  const draft = routeDraft(name, strategy);
  return <>
    <Button type="button" size="sm" onClick={() => {
      setName('');
      setStrategy('direct');
      setOpen(true);
    }}>
      <Plus size={16} />{t('models.addMenu.label')}
    </Button>
    <Dialog isOpen={open} onClose={() => setOpen(false)} title={t('models.addMenu.label')}>
      <form className="space-y-4" onSubmit={event => {
        event.preventDefault();
        if (!draft) return;
        setOpen(false);
        if (draft.kind === 'ordinary') onCreateAlias(draft.alias);
        else onCreateAggregate(draft.alias, draft.adaptiveSplit);
      }}>
        <label className="block text-sm font-medium">
          {t('models.aliasName')}
          <Input required value={name} onChange={e => setName(e.target.value)} placeholder={t('models.aliasPlaceholder')} />
        </label>
        <fieldset className="space-y-2">
          <legend className="text-sm font-medium">{t('models.addMenu.strategy')}</legend>
          {strategies.map(key => (
            <label key={key} className="flex cursor-pointer items-start gap-3 rounded-lg border p-3 has-[:checked]:border-primary has-[:checked]:bg-muted">
              <input className="mt-1" type="radio" name="strategy" value={key} checked={key === strategy} onChange={() => setStrategy(key)} />
              <span className="text-sm font-medium">{t(`models.addMenu.${key}`)}
                <span className="block text-xs font-normal text-muted-foreground">{t(`models.addMenu.${key}Hint`)}</span>
              </span>
            </label>
          ))}
        </fieldset>
        <div className="flex justify-end"><Button type="submit" disabled={!draft}>{t('models.addMenu.next')}</Button></div>
      </form>
    </Dialog>
  </>;
}
