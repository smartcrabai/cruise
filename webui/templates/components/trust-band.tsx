export default function TrustBand(props) {
  return (
    <div data-trust-notice="true" role="status" class="my-2 space-y-2 rounded border border-amber-300 dark:border-amber-700 bg-amber-100/80 dark:bg-amber-900/80 px-4 py-3 text-sm text-amber-900 dark:text-amber-100">
      <p class="font-medium">{props.blocked}</p>
      <p class="break-all">{props.files}</p>
      {props.recordError && <p class="break-all">{props.recordError}</p>}
      <p class="break-all font-mono text-xs">{props.how}</p>
      <p class="text-xs">{props.warning}</p>
      <button type="button" hx-post="/webui/trust" hx-vals={props.vals} hx-target="closest [data-trust-notice]" hx-swap="outerHTML" hx-disable="this" class="px-4 py-2 rounded bg-amber-700 hover:bg-amber-600 text-white text-sm">{props.button}</button>
    </div>
  );
}
