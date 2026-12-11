export type Filter = {query:string;category:string;state:string};
export function filterTorrents<T extends {name:string|null;hash:string;paused:boolean;stats:{finished?:boolean}|null;labels:{category:string;tags:string[]}}>(rows:T[],filter:Filter):T[];
