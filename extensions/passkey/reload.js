// Lab development only. A navigation reloads our own unpacked extension once.
if(!sessionStorage.getItem('reloaded')){sessionStorage.setItem('reloaded','yes');chrome.runtime.reload();}
