// Chrome/Edge's supported proxy API, without modifying page JavaScript.
const api=chrome.webAuthenticationProxy;
let port=null, connecting=false, attached=false;
const pending=new Map();const waiters=[];
function ready(value){for(const reply of waiters.splice(0))reply({attached:value});}
async function detach(){attached=false;pending.clear();try{await api.detach();}catch{}await chrome.action.setBadgeText({text:''});}
function complete(kind,details){return kind==='create'?api.completeCreateRequest(details):kind==='get'?api.completeGetRequest(details):api.completeIsUvpaaRequest(details);}
function connect(){
 if(port||connecting)return;connecting=true;
 const native=chrome.runtime.connectNative('com.anyremote.passkey');port=native;
 native.onMessage.addListener(async message=>{
  if(port!==native)return;
  try{
   if(message.kind==='attached'){await api.attach();attached=true;ready(true);await chrome.action.setBadgeText({text:'ON'});return;}
   const kind=pending.get(message.id);if(!kind)return;pending.delete(message.id);
   const details={requestId:message.id};
   if(message.error)details.error=message.error;
   else if(kind==='uvpaa')details.isUvpaa=message.isUvpaa===true;
   else details.responseJson=JSON.stringify(message.response);
   await complete(kind,details);
  }catch(error){console.error('Passkey completion failed:',error.message);if(!attached){ready(false);native.disconnect();}}
 });
 native.onDisconnect.addListener(()=>{void chrome.runtime.lastError;if(port===native){port=null;connecting=false;ready(false);void detach();}});
 connecting=false;
}
function request(kind,event){
 if(!port){void complete(kind,kind==='uvpaa'?{requestId:event.requestId,isUvpaa:false}:{requestId:event.requestId,error:{name:'NotAllowedError',message:'Remote session disconnected'}});return;}
 pending.set(event.requestId,kind);
 let options;
 try{if(event.requestDetailsJson)options=JSON.parse(event.requestDetailsJson);port.postMessage({kind,id:event.requestId,options});}
 catch{pending.delete(event.requestId);void complete(kind,kind==='uvpaa'?{requestId:event.requestId,isUvpaa:false}:{requestId:event.requestId,error:{name:'OperationError',message:'Passkey forwarding unavailable'}});}
}
api.onCreateRequest.addListener(event=>request('create',event));
api.onGetRequest.addListener(event=>request('get',event));
api.onIsUvpaaRequest.addListener(event=>request('uvpaa',event));
api.onRequestCanceled.addListener(id=>{if(pending.delete(id))port?.postMessage({kind:'cancel',id});});
api.onRemoteSessionStateChange.addListener(connect);
chrome.action.onClicked.addListener(connect);
chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
chrome.runtime.onMessageExternal.addListener((message,sender,reply)=>{if(message?.kind==='status'){reply({attached});return;}if(message?.kind==='connect'){if(attached){reply({attached:true});return;}waiters.push(reply);connect();return true;}});
connect();
