// Written for HatchZip: saves the RAR 5.0 decoder between two files of a
// solid archive and restores it (see vendor/unrar-ng-sys/HATCHZIP.md).
// It only reads and sets the state of the decompressor. The UnRAR license
// asks for this paragraph in the source comments of modified UnRAR source:
//
//   UnRAR source code may be used in any software to handle
//   RAR archives without limitations free of charge, but cannot be
//   used to develop RAR (WinRAR) compatible archiver and to
//   re-create RAR compression algorithm, which is proprietary.
//   Distribution of modified UnRAR source code in separate form
//   or as a part of other software is permitted, provided that
//   full text of this paragraph, starting from "UnRAR source code"
//   words, is included in license, or in documentation if license
//   is not available, and in source code comments of resulting package.

// The format, every number little endian:
//
//   magic      8 bytes "HZRAR5S1"
//   window     8 bytes, the window's size, 0 when no file was decoded yet
//              and nothing follows
//   position   8 bytes, where the next byte goes in the window
//   held       8 bytes, how much of the window is saved: all of it once it
//              was filled, otherwise the bytes before the position
//   distances  4 * 8 bytes
//   length     4 bytes, the last match length
//   tables     1 byte, 0 when no Huffman table was read, otherwise 1
//   lengths    306 + 64 + 16 + 44 bytes, the code lengths the four tables
//              are built from: literals, distances, low distances, repeated
//              distances
//   the window's bytes from its start, `held` of them
//
// The RAR 7.0 algorithm has no place in it: `rar` uses that one only for
// dictionaries over 4 GiB, and no test covers a window it wrapped. So
// SaveState refuses it, and its larger distance alphabet does not fit here.

static const byte StateMagic[8]={'H','Z','R','A','R','5','S','1'};
static const uint StateHeadSize=16;
static const uint StateFixedSize=8+8+4*8+4+1;


static void StatePut(byte *&P,uint64 V,uint Size)
{
  for (uint I=0;I<Size;I++)
    *P++=byte(V>>(8*I));
}


static uint64 StateGet(const byte *&P,uint Size)
{
  uint64 V=0;
  for (uint I=0;I<Size;I++)
    V|=uint64(*P++)<<(8*I);
  return V;
}


// Gets back the code lengths MakeDecodeTables built the table from. Symbols
// of the same length are neighbours in DecodeNum, and DecodeLen gives how
// many there are of each length.
static bool StateTableLengths(const DecodeTable &Dec,byte *Lengths,uint Size)
{
  memset(Lengths,0,Size);
  if (Dec.MaxNum!=Size)
    return false;
  uint Pos=0,PrevLimit=0;
  for (uint I=1;I<16;I++)
  {
    uint Limit=Dec.DecodeLen[I]>>(16-I);
    if (Limit<2*PrevLimit || Limit-2*PrevLimit>Size-Pos || Dec.DecodePos[I]!=Pos)
      return false;
    for (uint Count=Limit-2*PrevLimit;Count>0;Count--)
    {
      if (Dec.DecodeNum[Pos]>=Size)
        return false;
      Lengths[Dec.DecodeNum[Pos++]]=I;
    }
    PrevLimit=Limit;
  }
  return true;
}


// Transfers the window in pieces, so a caller can hash and write it without
// another copy of it in memory.
static bool StateMoveWindow(RARSTATEPROC Proc,LPARAM UserData,byte *Data,size_t Size)
{
  const size_t MaxPiece=0x100000;
  while (Size>0)
  {
    size_t Piece=Min(Size,MaxPiece);
    if (Proc(UserData,Data,Piece)!=1)
      return false;
    Data+=Piece;
    Size-=Piece;
  }
  return true;
}


// Must be called only between two files, after the last one was unpacked
// with a valid checksum. Everything else UnpInitData resets for each file.
int Unpack::SaveState(RARSTATEPROC Proc,LPARAM UserData)
{
  byte Buf[StateHeadSize+StateFixedSize+HUFF_TABLE_SIZEB],*P=Buf;
  memcpy(P,StateMagic,sizeof(StateMagic));
  P+=sizeof(StateMagic);

  if (Fragmented || ExtraDist)
    return ERAR_UNKNOWN_FORMAT;
  if (Window==nullptr)
  {
    // Init lost the window it had when it could not allocate a larger one.
    if (AllocWinSize!=0)
      return ERAR_NO_MEMORY;
    StatePut(P,0,8);
    return Proc(UserData,Buf,P-Buf)==1 ? ERAR_SUCCESS:ERAR_EWRITE;
  }

  // A file that ended as it should has written out everything it decoded.
  if (WrPtr!=UnpPtr || UnpPtr>=MaxWinSize || LastLength>MAX_INC_LZ_MATCH)
    return ERAR_BAD_DATA;

  // FirstWinDone lags one step behind the position.
  size_t Held=FirstWinDone || PrevPtr>UnpPtr ? MaxWinSize:UnpPtr;

  StatePut(P,MaxWinSize,8);
  StatePut(P,UnpPtr,8);
  StatePut(P,Held,8);
  for (uint I=0;I<ASIZE(OldDist);I++)
    StatePut(P,OldDist[I]==(size_t)-1 ? ~uint64(0):OldDist[I],8);
  StatePut(P,LastLength,4);
  StatePut(P,TablesRead5,1);

  memset(P,0,HUFF_TABLE_SIZEB);
  if (TablesRead5 && (!StateTableLengths(BlockTables.LD,P,NC) ||
      !StateTableLengths(BlockTables.DD,P+NC,DCB) ||
      !StateTableLengths(BlockTables.LDD,P+NC+DCB,LDC) ||
      !StateTableLengths(BlockTables.RD,P+NC+DCB+LDC,RC)))
    return ERAR_BAD_DATA;
  P+=HUFF_TABLE_SIZEB;

  return Proc(UserData,Buf,P-Buf)==1 &&
         StateMoveWindow(Proc,UserData,Window,Held) ? ERAR_SUCCESS:ERAR_EWRITE;
}


// Treats what it reads as hostile: StateSize is the length of all of it, and
// no window above MaxWindow is allocated. Whatever passes the checks leaves
// a decoder that stays inside its window whatever it then decodes. After an
// error the decoder must not be used.
int Unpack::LoadState(uint64 StateSize,uint64 MaxWindow,RARSTATEPROC Proc,LPARAM UserData)
{
  // Only a decoder that has not decoded anything takes a state. Without a
  // window but with its size, Init would return before allocating one.
  if (Window!=nullptr || AllocWinSize!=0 || Fragmented)
    return ERAR_UNKNOWN;

  byte Buf[StateFixedSize+HUFF_TABLE_SIZEB];
  if (StateSize<StateHeadSize)
    return ERAR_BAD_DATA;
  if (Proc(UserData,Buf,StateHeadSize)!=1)
    return ERAR_EREAD;
  if (memcmp(Buf,StateMagic,sizeof(StateMagic))!=0)
    return ERAR_UNKNOWN_FORMAT;
  const byte *P=Buf+sizeof(StateMagic);
  uint64 WinSize=StateGet(P,8);
  if (WinSize==0)
    return StateSize==StateHeadSize ? ERAR_SUCCESS:ERAR_BAD_DATA;
  if (WinSize>MaxWindow)
    return ERAR_LARGE_DICT;
  // Init never makes a smaller window, and rejects one it cannot address.
  if (WinSize<0x40000 || StateSize<StateHeadSize+sizeof(Buf))
    return ERAR_BAD_DATA;

  if (Proc(UserData,Buf,sizeof(Buf))!=1)
    return ERAR_EREAD;
  P=Buf;
  uint64 Position=StateGet(P,8);
  uint64 Held=StateGet(P,8);
  uint64 Dist[ASIZE(OldDist)];
  for (uint I=0;I<ASIZE(Dist);I++)
    Dist[I]=StateGet(P,8);
  uint64 Length=StateGet(P,4);
  uint64 Tables=StateGet(P,1);

  // CopyString refuses a distance that leaves the window, but takes 0, which
  // no archive can hold and which copies what the window's memory held
  // before. It takes any length, and MakeDecodeTables any code length below
  // 16.
  for (uint I=0;I<ASIZE(Dist);I++)
    if (Dist[I]==0)
      return ERAR_BAD_DATA;
  if (Position>=WinSize || Held!=Position && Held!=WinSize ||
      StateSize!=StateHeadSize+sizeof(Buf)+Held ||
      Length>MAX_INC_LZ_MATCH || Tables>1)
    return ERAR_BAD_DATA;
  for (uint I=0;I<HUFF_TABLE_SIZEB;I++)
    if (P[I]>15 || P[I]!=0 && Tables==0)
      return ERAR_BAD_DATA;

  Init(WinSize,false); // Throws std::bad_alloc.
  if (Fragmented)
    return ERAR_NO_MEMORY;
  UnpInitData(false);

  if (!StateMoveWindow(Proc,UserData,Window,(size_t)Held))
    return ERAR_EREAD;

  UnpPtr=WrPtr=PrevPtr=(size_t)Position;
  FirstWinDone=Held==WinSize;
  // What UnpWriteBuf leaves once everything is written.
  WriteBorder=WrapUp(UnpPtr+Min(MaxWinSize,UNPACK_MAX_WRITE));
  for (uint I=0;I<ASIZE(OldDist);I++)
    OldDist[I]=Dist[I]>(size_t)-1 ? (size_t)-1:(size_t)Dist[I];
  LastLength=(uint)Length;
  if (Tables!=0)
  {
    byte Lengths[HUFF_TABLE_SIZEB];
    memcpy(Lengths,P,sizeof(Lengths));
    MakeDecodeTables(Lengths,&BlockTables.LD,NC);
    MakeDecodeTables(Lengths+NC,&BlockTables.DD,DCB);
    MakeDecodeTables(Lengths+NC+DCB,&BlockTables.LDD,LDC);
    MakeDecodeTables(Lengths+NC+DCB+LDC,&BlockTables.RD,RC);
    TablesRead5=true;
  }
  return ERAR_SUCCESS;
}

// HatchZip: a fresh decoder per segment. Only a final segment can pass the
// whole-member CRC check. Rust separately requires a fully checked ordinary
// pass and compares every segment and every saved state before punching.
int Unpack::DecodePiece(Archive &Arc,int64 Target,uint64 *Cursor)
{
  FileHeader &H=Arc.FileHead;
  if (Arc.Format!=RARFMT50 || H.UnpVer!=VER_PACK5 || H.Encrypted ||
      H.SplitBefore || H.SplitAfter || H.FileHash.Type!=HASH_CRC32 ||
      H.PackSize<=0 || H.UnpSize<=0 || Target<=0 || Cursor[2]>0xffffffff ||
      Cursor[0]>=uint64(H.PackSize) || Cursor[1]>=uint64(H.UnpSize) ||
      (Cursor[0]==0)!=(Cursor[1]==0) || Arc.NextBlockPos<H.PackSize ||
      (H.Solid && Window==nullptr) || H.WinSize>0x4000000 || H.Method==0 || H.Method>5)
    return ERAR_BAD_DATA;
  int64 Left=H.PackSize-int64(Cursor[0]);
  // The same decoder can have finished a preceding solid member.
  PieceEnded=false;
  PieceRead=0;
  PieceStart=int64(Cursor[1]);
  PieceTarget=Min(Target,H.UnpSize);
  if (PieceTarget<=PieceStart || (PieceStart!=0 && Window==nullptr))
    return ERAR_BAD_DATA;
  Arc.QOpenUnload();
  Arc.Seek(Arc.NextBlockPos-Left,SEEK_SET);
  Arc.GetCommandData()->DllOpMode=RAR_TEST;
  UnpIO->Init();
  UnpIO->SetFiles(&Arc,nullptr);
  UnpIO->SetTestMode(true);
  UnpIO->EnableShowProgress(false);
  UnpIO->SetPackedSizeToRead(Left);
  UnpIO->UnpHash.Init(HASH_CRC32,1);
  UnpIO->UnpHash.ResumeCRC32(uint(Cursor[2]));
  bool Continued=H.Solid || PieceStart!=0;
  Init(H.WinSize,Continued);
  SetDestSize(H.UnpSize);
  ExtraDist=false;
  Unpack5(Continued);
  // Subsequent whole members inherit the window, never this output offset.
  PieceTarget=0;
  if (!Filters.empty() || WrPtr!=UnpPtr || WrittenFileSize!=PieceStart+UnpIO->CurUnpWrite)
    return ERAR_BAD_DATA;
  if (PieceEnded)
  {
    if (PieceStart+UnpIO->CurUnpWrite!=H.UnpSize || !UnpIO->UnpHash.Cmp(&H.FileHash,nullptr))
      return ERAR_BAD_DATA;
    PieceRead=Left;
  }
  else if (PieceRead<=0 || PieceRead>=Left || UnpIO->CurUnpWrite<=0)
    return ERAR_BAD_DATA;
  Cursor[0]+=PieceRead;
  Cursor[1]+=UnpIO->CurUnpWrite;
  Cursor[2]=UnpIO->UnpHash.GetCRC32();
  return ERAR_SUCCESS;
}
