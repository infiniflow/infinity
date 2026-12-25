import ColumnIcon from '/public/column.svg';
import IndexIcon from '/public/index.svg';
import SegmentIcon from '/public/segment.svg';

export enum Leaf {
  Columns = 'Columns',
  Indexes = 'Indexes',
  Segments = 'Segments'
}

export const LeafIconMap = {
  [Leaf.Columns]: <ColumnIcon className="h-4 w-4"></ColumnIcon>,
  [Leaf.Indexes]: <IndexIcon className="h-4 w-4"></IndexIcon>,
  [Leaf.Segments]: <SegmentIcon className="h-4 w-4"></SegmentIcon>
};
