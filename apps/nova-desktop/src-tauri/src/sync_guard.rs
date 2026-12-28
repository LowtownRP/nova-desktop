use sha2::{Digest,Sha256};
use std::collections::BTreeMap;
use std::path::{Path,PathBuf};
use std::fs;
use std::io::Write;

pub type VersionMap=BTreeMap<String,String>;
pub fn digest(bytes:&[u8])->String {
    use std::fmt::Write as _;
    let mut out=String::with_capacity(64);
    for b in Sha256::digest(bytes){let _=write!(out,"{b:02x}");}
    out
}

pub fn linked(path:&Path)->bool{
    let Ok(meta)=path.symlink_metadata() else { return false; };
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        // Includes directory junctions and other reparse points.
        if meta.file_attributes() & 0x400 != 0 {return true;}
    }
    meta.is_symlink()
}

pub struct Versions {
    path:PathBuf,
    records:VersionMap,
}
#[derive(PartialEq,Debug)]
pub enum Change { Same, Transfer, KeepDest, Conflict }
#[derive(PartialEq,Debug)]
pub enum DeleteAction { Keep, Delete, Conflict }
impl Versions {
    pub fn load(dir:PathBuf,scope:&str)->Result<Self,String>{
        fs::create_dir_all(&dir).map_err(|e|e.to_string())?;
        let path=dir.join(format!("{}.json",digest(scope.as_bytes())));
        let records = match fs::read(&path) {
            Ok(raw)=>serde_json::from_slice(&raw).map_err(|_|"Historique de synchronisation illisible.")?,
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>VersionMap::new(),
            Err(e)=>return Err(e.to_string()),
        };
        Ok(Self{path,records})
    }
    pub fn has_baseline(&self)->bool{
        !self.records.is_empty()
    }
    // 3-way compare: transfer only if dest still matches base; if source still matches base while dest moved ahead, keep dest (not a conflict).
    pub fn compare(&self,name:&str,source:&str,dest:Option<&str>)->Change{
        if dest==Some(source) {return Change::Same;}
        let previous=self.records.get(&digest(name.as_bytes())).map(String::as_str);
        if dest==previous {return Change::Transfer;}
        if previous==Some(source) && dest.is_some() {return Change::KeepDest;}
        Change::Conflict
    }
    // A deletion is safe only when the path was previously synced and destination still matches that common hash.
    pub fn compare_delete(&self,name:&str,dest_hash:&str)->DeleteAction{
        match self.records.get(&digest(name.as_bytes())).map(String::as_str) {
            None => DeleteAction::Keep,
            Some(prev) if prev==dest_hash => DeleteAction::Delete,
            Some(_) => DeleteAction::Conflict,
        }
    }
    pub fn record(&mut self,name:&str,hash:String){
        self.records.insert(digest(name.as_bytes()),hash);
    }
    pub fn forget(&mut self,name:&str){
        self.records.remove(&digest(name.as_bytes()));
    }
    pub fn clear(&mut self){
        self.records.clear();
    }
    pub fn save(&self)->Result<(),String>{
        let raw=serde_json::to_vec(&self.records).map_err(|e|e.to_string())?;
        if fs::read(&self.path).is_ok_and(|r|r==raw){return Ok(());}
        replace(&self.path,&raw,None,false)
    }
}

pub fn current(path:&Path)->Result<Option<String>,String>{
    if linked(path){return Err("Lien ou jonction ignoré.".into());}
    match fs::metadata(path){
        Ok(m) if m.is_file() && m.len()<=3_145_728=>fs::read(path).map(|r|Some(digest(&r))).map_err(|e|e.to_string()),
        Ok(_)=>Err("Destination invalide ou trop volumineuse.".into()),
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(e.to_string()),
    }
}

pub fn replace(path:&Path,bytes:&[u8],expected:Option<&str>,check:bool)->Result<(),String>{
    let dir=path.parent().ok_or("Emplacement manquant")?;
    fs::create_dir_all(dir).map_err(|e|e.to_string())?;
    let tick=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let tmp=dir.join(format!(".nova-tmp-{}-{tick}",std::process::id()));
    let mut f=fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e|e.to_string())?;
    let write=f.write_all(bytes).and_then(|_|f.sync_all());
    drop(f);
    let result=(||{
        write.map_err(|e|e.to_string())?;
        if check && current(path)?.as_deref()!=expected {
            return Err("Le fichier a changé pendant le transfert. Copie PC préservée.".into());
        }
        fs::rename(&tmp,path).map_err(|e|e.to_string())
    })();
    if result.is_err(){let _=fs::remove_file(&tmp);}
    result
}

pub fn remove_if_unchanged(root:&Path,path:&Path,expected:&str)->Result<bool,String>{
    if linked(path){return Err("Lien ou jonction ignoré.".into());}
    match current(path)? {
        None => return Ok(false),
        Some(actual) if actual!=expected => {
            return Err("Le fichier a changé avant suppression. Copie PC préservée.".into());
        }
        Some(_) => {}
    }
    fs::remove_file(path).map_err(|e|e.to_string())?;
    let mut cur=path.parent().map(Path::to_path_buf);
    while let Some(dir)=cur {
        if dir==root || !dir.starts_with(root) {break;}
        if fs::remove_dir(&dir).is_err() {break;}
        cur=dir.parent().map(Path::to_path_buf);
    }
    Ok(true)
}

#[cfg(test)]
mod tests{
    use super::*;
    fn temp(id:&str)->PathBuf{
        std::env::temp_dir().join(format!("nova-sync-{}-{id}",std::process::id()))
    }
    #[test]
    fn only_common_base_can_be_updated(){
        let dir=temp("scope");
        let mut v=Versions::load(dir.clone(),"one").unwrap();
        assert_eq!(v.compare("src","a",None),Change::Transfer);
        assert_eq!(v.compare("src","a",Some("b")),Change::Conflict);
        v.record("src","a".into());v.save().unwrap();
        let other=Versions::load(dir.clone(),"two").unwrap();
        assert_eq!(other.compare("src","b",Some("a")),Change::Conflict);
        let v=Versions::load(dir.clone(),"one").unwrap();
        assert_eq!(v.compare("src","b",Some("a")),Change::Transfer);
        assert_eq!(v.compare("src","b",Some("b")),Change::Same);
        assert_eq!(v.compare("src","a",Some("c")),Change::KeepDest);
        assert_eq!(v.compare("src","b",Some("c")),Change::Conflict);
        assert_eq!(v.compare("src","b",None),Change::Conflict);
        fs::remove_file(v.path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn editor_wins(){
        let dir=temp("editor");
        let p=dir.join("a");
        replace(&p,b"initial",None,true).unwrap();
        let expected=current(&p).unwrap();
        fs::write(&p,b"user").unwrap();
        assert!(replace(&p,b"other",expected.as_deref(),true).is_err());
        assert_eq!(fs::read(&p).unwrap(),b"user");
        let now=current(&p).unwrap();
        replace(&p,b"next",now.as_deref(),true).unwrap();
        assert_eq!(fs::read(&p).unwrap(),b"next");
        fs::remove_file(p).unwrap();
        fs::remove_dir(dir).unwrap();
    }
    #[test]
    fn excluded_paths(){
        let dir=temp("dir");
        for name in ["../other","a/.env","a/.git/x","node_modules/test","id_rsa","data:123","dir. /x"]{
            assert!(super::super::safe_local_subpath(&dir,name).is_err(),"{name}");
        }
        assert!(super::super::safe_local_subpath(&dir,"src/app.rs").is_ok());
    }
    #[test]
    fn missing_folder_not_a_delete(){
        let f=super::super::local_stamp(temp("missing").to_string_lossy().to_string()).unwrap();
        assert_eq!(f["exists"],false);
    }
    #[test]
    fn proven_delete_only_for_synced_unchanged_files(){
        let dir=temp("del");
        let _=fs::remove_dir_all(&dir);
        let mut v=Versions::load(dir.clone(),"proj").unwrap();
        assert!(!v.has_baseline());
        // Never synced -> MUST keep!
        assert_eq!(v.compare_delete("index.html","h1"),DeleteAction::Keep);
        v.record("index.html","h1".into());
        assert!(v.has_baseline());
        // Synced & destination still matches baseline -> proven safe delete!
        assert_eq!(v.compare_delete("index.html","h1"),DeleteAction::Delete);
        // Synced & destination modified since last sync -> conflict!
        assert_eq!(v.compare_delete("index.html","h2"),DeleteAction::Conflict);
        v.forget("index.html");
        assert!(!v.has_baseline());
        assert_eq!(v.compare_delete("index.html","h1"),DeleteAction::Keep);
        let _=fs::remove_dir_all(&dir);
    }
    #[test]
    fn remove_if_unchanged_protects_concurrent_edits(){
        let dir=temp("rmguard");
        let _=fs::remove_dir_all(&dir);
        let sub=dir.join("sub");
        let file=sub.join("a.txt");
        replace(&file,b"v1",None,true).unwrap();
        let h1=current(&file).unwrap().unwrap();
        fs::write(&file,b"edited").unwrap();
        // Concurrent edit must block deletion!
        assert!(remove_if_unchanged(&dir,&file,&h1).is_err());
        assert!(file.exists());
        // Matching current hash deletes file & cleans empty parent dir inside root!
        let h2=current(&file).unwrap().unwrap();
        assert!(remove_if_unchanged(&dir,&file,&h2).unwrap());
        assert!(!file.exists());
        assert!(!sub.exists());
        assert!(dir.exists());
        let _=fs::remove_dir_all(&dir);
    }
}
